//! Version checks for the bundled backend tools.
//!
//! Installed versions come from each tool's own `--version` output, so this
//! module never trusts a manifest or a filename. Latest versions come from the
//! same upstream sources the vendor fetch script uses. All network access is
//! injected through [`LatestVersions`]; tests use a fake and never connect.
//!
//! Linux packages manage these tools, so non-Windows hosts report
//! [`ToolUpdateStatus::ManagedExternally`] instead of second-guessing the
//! distribution. Nova's own updater lives in [`crate::updater_service`].

use std::fmt;
use std::time::Duration;

use serde::Deserialize;

use crate::diagnostics_bundle::EngineVersions;
use crate::health_check::{HealthProbe, SystemProbe, Tool};

const TOOL_TIMEOUT: Duration = Duration::from_secs(3);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_BODY_BYTES: u64 = 64 * 1024;
const MPV_WINDOWS_RELEASES: &str =
    "https://api.github.com/repos/shinchiro/mpv-winbuild-cmake/releases/latest";
const YTDLP_RELEASES: &str = "https://api.github.com/repos/yt-dlp/yt-dlp/releases/latest";
const RQBIT_RELEASES: &str = "https://api.github.com/repos/ikatson/rqbit/releases/latest";
const FFMPEG_WINDOWS_VERSION: &str = "https://www.gyan.dev/ffmpeg/builds/release-version";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Windows,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolUpdateStatus {
    UpToDate,
    UpdateAvailable,
    /// Installed, but the two version shapes cannot be compared.
    Unknown,
    NotInstalled,
    /// The distribution (or another package layer) owns this tool.
    ManagedExternally,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolUpdate {
    pub tool: Tool,
    pub label: &'static str,
    pub installed: Option<String>,
    pub latest: Option<String>,
    pub status: ToolUpdateStatus,
}

impl ToolUpdate {
    pub fn summary(&self) -> String {
        match self.status {
            ToolUpdateStatus::UpdateAvailable => format!(
                "{} {} -> {}",
                self.label,
                self.installed.as_deref().unwrap_or("?"),
                self.latest.as_deref().unwrap_or("?")
            ),
            ToolUpdateStatus::UpToDate => format!(
                "{} {} (up to date)",
                self.label,
                self.installed.as_deref().unwrap_or("?")
            ),
            ToolUpdateStatus::Unknown => format!(
                "{} {} (latest {})",
                self.label,
                self.installed.as_deref().unwrap_or("?"),
                self.latest.as_deref().unwrap_or("?")
            ),
            ToolUpdateStatus::NotInstalled => format!("{} not installed", self.label),
            ToolUpdateStatus::ManagedExternally => {
                format!("{} managed by the system", self.label)
            }
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolUpdateReport {
    pub tools: Vec<ToolUpdate>,
    pub checked_at_unix_secs: u64,
}

impl ToolUpdateReport {
    /// One line for the OSD when at least one tool has a newer upstream build.
    pub fn notice(&self) -> Option<String> {
        let updates: Vec<String> = self
            .tools
            .iter()
            .filter(|tool| tool.status == ToolUpdateStatus::UpdateAvailable)
            .map(ToolUpdate::summary)
            .collect();
        (!updates.is_empty()).then(|| format!("Tool updates: {}", updates.join("; ")))
    }

    pub fn engines(&self) -> EngineVersions {
        let mut engines = EngineVersions::default();
        for tool in &self.tools {
            let installed = tool.installed.clone();
            match tool.tool {
                Tool::Mpv => engines.mpv = installed,
                Tool::Ffmpeg => engines.ffmpeg = installed,
                Tool::YtDlp => engines.yt_dlp = installed,
                Tool::Rqbit => engines.rqbit = installed,
                Tool::Ffprobe => {}
            }
        }
        engines
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolUpdateError {
    Http,
    Protocol,
    Unsupported,
}

impl fmt::Display for ToolUpdateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Http => "the tool release request failed",
            Self::Protocol => "the tool release response could not be read",
            Self::Unsupported => "this tool has no upstream version source",
        })
    }
}

impl std::error::Error for ToolUpdateError {}

/// Installed versions, already reduced to the comparable version token.
pub trait InstalledVersions: Send + Sync {
    fn installed(&self, tool: Tool) -> Option<String>;
}

/// Production probe: runs each tool's own version command.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemInstalled;

impl InstalledVersions for SystemInstalled {
    fn installed(&self, tool: Tool) -> Option<String> {
        let probe = SystemProbe;
        let info = probe.tool(tool, TOOL_TIMEOUT).ok().flatten()?;
        if tool == Tool::Mpv {
            // Keep the build suffix so an embedded build date stays comparable
            // with the upstream Windows build date.
            return mpv_token(&info.version);
        }
        extract_version(&info.version)
    }
}

fn mpv_token(raw: &str) -> Option<String> {
    raw.split_whitespace()
        .map(|token| token.trim_start_matches(['v', 'V']))
        .find(|token| {
            token.contains('.') && token.chars().next().is_some_and(|c| c.is_ascii_digit())
        })
        .map(str::to_owned)
}

/// Latest upstream versions. `None` means upstream does not publish a
/// comparable version for this tool/platform.
pub trait LatestVersions: Send + Sync {
    fn latest(&self, tool: Tool) -> Result<Option<String>, ToolUpdateError>;
}

/// Production source: the same endpoints used by the vendor fetch script.
pub struct HttpLatestVersions {
    agent: ureq::Agent,
}

impl HttpLatestVersions {
    pub fn new() -> Self {
        let agent = ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_recv_response(Some(TOTAL_TIMEOUT))
            .build()
            .into();
        Self { agent }
    }

    fn get(&self, url: &str) -> Result<String, ToolUpdateError> {
        let host = url
            .strip_prefix("https://")
            .and_then(|rest| rest.split(['/', '?', '#']).next())
            .ok_or(ToolUpdateError::Unsupported)?;
        if host != "api.github.com" && host != "www.gyan.dev" {
            return Err(ToolUpdateError::Unsupported);
        }
        let response = self
            .agent
            .get(url)
            .header(
                "User-Agent",
                concat!("nova-player/", env!("CARGO_PKG_VERSION")),
            )
            .header("Accept", "application/vnd.github+json, text/plain")
            .call()
            .map_err(|_| ToolUpdateError::Http)?;
        if response.status().as_u16() != 200 {
            return Err(ToolUpdateError::Http);
        }
        let mut body = Vec::new();
        use std::io::Read;
        response
            .into_body()
            .into_reader()
            .take(MAX_BODY_BYTES + 1)
            .read_to_end(&mut body)
            .map_err(|_| ToolUpdateError::Http)?;
        if body.len() as u64 > MAX_BODY_BYTES {
            return Err(ToolUpdateError::Protocol);
        }
        Ok(String::from_utf8_lossy(&body).into_owned())
    }

    fn github_tag(&self, url: &str) -> Result<Option<String>, ToolUpdateError> {
        #[derive(Deserialize)]
        struct Release {
            tag_name: String,
        }
        let body = self.get(url)?;
        let release: Release =
            serde_json::from_str(&body).map_err(|_| ToolUpdateError::Protocol)?;
        let tag = release.tag_name.trim().trim_start_matches(['v', 'V']);
        Ok((!tag.is_empty()).then(|| tag.to_owned()))
    }

    fn mpv_windows_date(&self) -> Result<Option<String>, ToolUpdateError> {
        #[derive(Deserialize)]
        struct Release {
            #[serde(default)]
            assets: Vec<Asset>,
        }
        #[derive(Deserialize)]
        struct Asset {
            name: String,
        }
        let body = self.get(MPV_WINDOWS_RELEASES)?;
        let release: Release =
            serde_json::from_str(&body).map_err(|_| ToolUpdateError::Protocol)?;
        for asset in release.assets {
            if let Some(date) = asset
                .name
                .strip_prefix("mpv-x86_64-")
                .and_then(|rest| rest.split('-').next())
            {
                if date.len() == 8 && date.chars().all(|c| c.is_ascii_digit()) {
                    return Ok(Some(date.to_owned()));
                }
            }
        }
        Ok(None)
    }

    fn ffmpeg_windows_version(&self) -> Result<Option<String>, ToolUpdateError> {
        let body = self.get(FFMPEG_WINDOWS_VERSION)?;
        let version = body.trim();
        let valid = !version.is_empty()
            && version.chars().all(|c| c.is_ascii_digit() || c == '.')
            && version.chars().any(|c| c.is_ascii_digit());
        Ok(valid.then(|| version.to_owned()))
    }
}

impl Default for HttpLatestVersions {
    fn default() -> Self {
        Self::new()
    }
}

impl LatestVersions for HttpLatestVersions {
    fn latest(&self, tool: Tool) -> Result<Option<String>, ToolUpdateError> {
        match tool {
            Tool::Mpv => self.mpv_windows_date(),
            Tool::Ffmpeg => self.ffmpeg_windows_version(),
            Tool::YtDlp => self.github_tag(YTDLP_RELEASES),
            Tool::Rqbit => self.github_tag(RQBIT_RELEASES),
            Tool::Ffprobe => Err(ToolUpdateError::Unsupported),
        }
    }
}

/// Compare installed and upstream versions. `None` means the two shapes are
/// not comparable (for example an mpv semver against a build date).
pub fn check(
    installed: &dyn InstalledVersions,
    source: &dyn LatestVersions,
    platform: Platform,
    now_unix_secs: u64,
) -> ToolUpdateReport {
    let mut tools = Vec::new();
    for (tool, label) in [
        (Tool::Mpv, "mpv"),
        (Tool::Ffmpeg, "FFmpeg"),
        (Tool::YtDlp, "yt-dlp"),
        (Tool::Rqbit, "rqbit"),
    ] {
        let current = installed.installed(tool);
        let Some(current) = current else {
            tools.push(ToolUpdate {
                tool,
                label,
                installed: None,
                latest: None,
                status: ToolUpdateStatus::NotInstalled,
            });
            continue;
        };
        if platform != Platform::Windows {
            tools.push(ToolUpdate {
                tool,
                label,
                installed: Some(current),
                latest: None,
                status: ToolUpdateStatus::ManagedExternally,
            });
            continue;
        }
        let latest = match source.latest(tool) {
            Ok(Some(latest)) => latest,
            Ok(None) => {
                tools.push(ToolUpdate {
                    tool,
                    label,
                    installed: Some(current),
                    latest: None,
                    status: ToolUpdateStatus::ManagedExternally,
                });
                continue;
            }
            Err(_) => {
                tools.push(ToolUpdate {
                    tool,
                    label,
                    installed: Some(current),
                    latest: None,
                    status: ToolUpdateStatus::Unknown,
                });
                continue;
            }
        };
        let newer = if tool == Tool::Mpv {
            match (mpv_date(&latest), mpv_date(&current)) {
                (Some(latest), Some(current)) => Some(latest > current),
                _ => None,
            }
        } else {
            is_newer(&latest, &current)
        };
        let status = match newer {
            Some(true) => ToolUpdateStatus::UpdateAvailable,
            Some(false) => ToolUpdateStatus::UpToDate,
            None => ToolUpdateStatus::Unknown,
        };
        tools.push(ToolUpdate {
            tool,
            label,
            installed: Some(current),
            latest: Some(latest),
            status,
        });
    }
    ToolUpdateReport {
        tools,
        checked_at_unix_secs: now_unix_secs,
    }
}

/// Pull the first dotted version token out of `tool --version` output.
pub fn extract_version(raw: &str) -> Option<String> {
    for token in raw.split(|c: char| c.is_whitespace() || c == ',' || c == ';') {
        let token = token.trim_start_matches(['v', 'V']);
        let core: String = token
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        let core = core.trim_matches('.').to_owned();
        if core.contains('.') && core.chars().any(|c| c.is_ascii_digit()) {
            return Some(core);
        }
    }
    None
}

fn numeric_components(version: &str) -> Vec<u64> {
    version
        .split(|c: char| !c.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .filter_map(|part| part.parse().ok())
        .collect()
}

/// `Some(true)` means `latest` is newer, `Some(false)` equal or older.
fn is_newer(latest: &str, installed: &str) -> Option<bool> {
    let latest = numeric_components(latest);
    let installed = numeric_components(installed);
    if latest.is_empty() || installed.is_empty() {
        return None;
    }
    for index in 0..latest.len().max(installed.len()) {
        let left = latest.get(index).copied().unwrap_or(0);
        let right = installed.get(index).copied().unwrap_or(0);
        if left != right {
            return Some(left > right);
        }
    }
    Some(false)
}

fn mpv_date(version: &str) -> Option<u64> {
    numeric_components(version)
        .into_iter()
        .find(|part| (10_000_000..=99_999_999).contains(part))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeInstalled(Vec<(Tool, &'static str)>);

    impl InstalledVersions for FakeInstalled {
        fn installed(&self, tool: Tool) -> Option<String> {
            self.0
                .iter()
                .find(|(candidate, _)| *candidate == tool)
                .map(|(_, version)| (*version).to_owned())
        }
    }

    struct FakeLatest(Vec<(Tool, &'static str)>);

    impl LatestVersions for FakeLatest {
        fn latest(&self, tool: Tool) -> Result<Option<String>, ToolUpdateError> {
            Ok(self
                .0
                .iter()
                .find(|(candidate, _)| *candidate == tool)
                .map(|(_, version)| (*version).to_owned()))
        }
    }

    #[test]
    fn version_tokens_come_from_real_tool_output() {
        assert_eq!(
            extract_version("ffmpeg version 7.1.1-full_build-www.gyan.dev").as_deref(),
            Some("7.1.1")
        );
        assert_eq!(
            extract_version("mpv v0.40.0-737-gabc def").as_deref(),
            Some("0.40.0")
        );
        assert_eq!(
            extract_version("2025.06.09\n").as_deref(),
            Some("2025.06.09")
        );
        assert_eq!(extract_version("rqbit 9.0.1").as_deref(), Some("9.0.1"));
        assert_eq!(extract_version("no version here"), None);
    }

    #[test]
    fn numeric_comparison_handles_dates_and_short_versions() {
        assert_eq!(is_newer("7.1.2", "7.1.1"), Some(true));
        assert_eq!(is_newer("7.1", "7.1.0"), Some(false));
        assert_eq!(is_newer("2025.06.09", "2025.6.1"), Some(true));
        assert_eq!(is_newer("v", "1.0"), None);
    }

    #[test]
    fn windows_report_marks_updates_and_skips_system_managed_tools() {
        let installed = FakeInstalled(vec![
            (Tool::Mpv, "0.40.0-20250601"),
            (Tool::Ffmpeg, "7.1.1"),
            (Tool::YtDlp, "2025.06.01"),
            (Tool::Rqbit, "9.0.0"),
        ]);
        let latest = FakeLatest(vec![
            (Tool::Mpv, "20250609"),
            (Tool::Ffmpeg, "7.1.1"),
            (Tool::YtDlp, "2025.06.09"),
            (Tool::Rqbit, "9.0.0"),
        ]);
        let report = check(&installed, &latest, Platform::Windows, 10);
        assert_eq!(report.tools.len(), 4);
        assert_eq!(report.tools[0].status, ToolUpdateStatus::UpdateAvailable);
        assert_eq!(report.tools[1].status, ToolUpdateStatus::UpToDate);
        assert_eq!(report.tools[2].status, ToolUpdateStatus::UpdateAvailable);
        assert_eq!(report.tools[3].status, ToolUpdateStatus::UpToDate);
        assert!(report.notice().unwrap().contains("yt-dlp"));
        assert_eq!(report.engines().rqbit.as_deref(), Some("9.0.0"));
    }

    #[test]
    fn missing_and_package_managed_tools_are_explicit() {
        let installed = FakeInstalled(vec![(Tool::Ffmpeg, "ffmpeg version 7.1.1")]);
        let report = check(&installed, &FakeLatest(Vec::new()), Platform::Other, 20);
        assert!(report
            .tools
            .iter()
            .any(|tool| tool.tool == Tool::Mpv && tool.status == ToolUpdateStatus::NotInstalled));
        assert!(report.tools.iter().any(|tool| {
            tool.tool == Tool::Ffmpeg && tool.status == ToolUpdateStatus::ManagedExternally
        }));
        assert_eq!(report.notice(), None);
    }
}

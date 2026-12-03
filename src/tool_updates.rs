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
        extract_version(&info.version)
    }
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
            Tool::Ffmpeg => self.ffmpeg_windows_version(),
            Tool::YtDlp => self.github_tag(YTDLP_RELEASES),
            Tool::Rqbit => self.github_tag(RQBIT_RELEASES),
            Tool::Ffprobe => Err(ToolUpdateError::Unsupported),
        }
    }
}

/// Compare installed and upstream versions. `None` means the two shapes are
/// not comparable (for example an native semver against a build date).
pub fn check(
    installed: &dyn InstalledVersions,
    source: &dyn LatestVersions,
    platform: Platform,
    now_unix_secs: u64,
) -> ToolUpdateReport {
    let mut tools = Vec::new();
    for (tool, label) in [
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
        let newer = is_newer(&latest, &current);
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

//! UI-free startup/runtime health checks.
//!
//! Every probe goes through [`HealthProbe`] so callers can run the same checks
//! in tests without starting FFmpeg, yt-dlp or rqbit. Output is a plain
//! report: the UI layer decides how (or whether) to display it. Diagnostics
//! are scrubbed of URLs and credentials before they enter a message.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crate::{artwork, library_maintenance, portable_mode, probe, settings, torrent, ytdlp};

/// Default freshness of a cached report. Callers may override it.
pub const DEFAULT_TTL: Duration = Duration::from_secs(60);
const TOOL_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_MESSAGE_CHARS: usize = 240;

/// How serious a failing check is. `Error` means a required feature is broken;
/// `Warning` means the app still works, but with reduced capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Info,
    Warning,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pass,
    Fail,
    Skip,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tool {
    Ffmpeg,
    Ffprobe,
    YtDlp,
    Rqbit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolInfo {
    pub path: PathBuf,
    pub version: String,
}

/// `Ok(None)` means the optional executable is simply not installed.
pub type ToolResult = Result<Option<ToolInfo>, String>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LibraryStatus {
    Missing,
    Healthy,
    Damaged(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArtworkStatus {
    Empty,
    Ready { files: usize, bytes: u64 },
    OverLimit { bytes: u64, limit: u64 },
}

/// Paths a report is computed against. Kept separate from the probe so tests
/// can point at harmless placeholders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthConfig {
    pub data: portable_mode::DataPaths,
    pub artwork_root: PathBuf,
    pub torrent_root: PathBuf,
}

impl HealthConfig {
    pub fn from_env() -> Self {
        let data = portable_mode::from_env();
        let artwork_root = artwork::ArtworkCache::default().root().to_path_buf();
        let torrent_root = torrent::cache_dir().unwrap_or_else(|_| data.root.join("torrents"));
        Self {
            data,
            artwork_root,
            torrent_root,
        }
    }
}

/// The only seam that can touch processes, the filesystem or the clock.
pub trait HealthProbe: Send + Sync {
    fn tool(&self, tool: Tool, timeout: Duration) -> ToolResult;
    fn decoders(&self, timeout: Duration) -> Result<Vec<String>, String>;
    fn library(&self, database: &Path, timeout: Duration) -> Result<LibraryStatus, String>;
    fn settings_text(&self, path: &Path) -> Result<Option<String>, String>;
    fn artwork(&self, root: &Path, timeout: Duration) -> Result<ArtworkStatus, String>;
    /// Metadata-only writability check: never creates a probe file.
    fn writable(&self, dir: &Path) -> bool;
    fn config(&self) -> HealthConfig;
    fn now(&self) -> Instant;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckResult {
    pub id: &'static str,
    pub label: &'static str,
    pub status: Status,
    pub severity: Severity,
    pub message: String,
    /// Human-readable destination, e.g. `Settings > Playback`. No GPUI here.
    pub settings_link: &'static str,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HealthSummary {
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub errors: usize,
    pub warnings: usize,
}

#[derive(Debug, Clone)]
pub struct HealthReport {
    pub checks: Vec<CheckResult>,
    pub summary: HealthSummary,
    pub elapsed: Duration,
    pub checked_at: SystemTime,
}

impl HealthReport {
    /// 0 = healthy, 1 = degraded (warnings only), 2 = a required check failed.
    pub fn suggested_exit_code(&self) -> i32 {
        if self.summary.errors > 0 {
            2
        } else if self.summary.warnings > 0 {
            1
        } else {
            0
        }
    }

    pub fn is_healthy(&self) -> bool {
        self.summary.failed == 0
    }
}

/// Drop whole URL-shaped tokens: version banners and error text come from
/// third-party tools and may carry userinfo, query tokens or local paths.
fn redact(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for token in text.split_whitespace() {
        let lower = token.to_ascii_lowercase();
        if token.contains("://") || lower.starts_with("magnet:?") {
            out.push_str("<redacted URL>");
        } else {
            out.push_str(token);
        }
        out.push(' ');
    }
    let trimmed = out.trim();
    let end = trimmed.floor_char_boundary(trimmed.len().min(MAX_MESSAGE_CHARS));
    trimmed[..end]
        .chars()
        .filter(|ch| !ch.is_control())
        .collect()
}

/// Run blocking work under a deadline.
// shortcut: timed-out workers are detached, not killed; SQLite's busy timeout
// bounds them. Add cancellation if long integrity checks become common.
fn bounded<T: Send + 'static>(
    timeout: Duration,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    let (tx, rx) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("nova-health-probe".into())
        .spawn(move || {
            let _ = tx.send(work());
        })
        .map_err(|error| format!("could not start health probe: {error}"))?;
    match rx.recv_timeout(timeout) {
        Ok(value) => Ok(value),
        Err(RecvTimeoutError::Timeout) => Err(format!(
            "health probe timed out after {:.1}s",
            timeout.as_secs_f64()
        )),
        Err(RecvTimeoutError::Disconnected) => Err("health probe stopped unexpectedly".into()),
    }
}

fn check(
    id: &'static str,
    label: &'static str,
    status: Status,
    severity: Severity,
    message: impl Into<String>,
    settings_link: &'static str,
) -> CheckResult {
    CheckResult {
        id,
        label,
        status,
        severity,
        message: redact(&message.into()),
        settings_link,
    }
}

fn tool_check(
    id: &'static str,
    label: &'static str,
    result: &ToolResult,
    optional: bool,
    hint: &'static str,
    settings_link: &'static str,
) -> CheckResult {
    let severity = if optional {
        Severity::Warning
    } else {
        Severity::Error
    };
    match result {
        Ok(Some(info)) => check(
            id,
            label,
            Status::Pass,
            severity,
            format!("{label} responded to its version check ({})", info.version),
            settings_link,
        ),
        Ok(None) if optional => check(id, label, Status::Skip, Severity::Info, hint, settings_link),
        Ok(None) => check(
            id,
            label,
            Status::Fail,
            severity,
            format!("{label} was not found. {hint}"),
            settings_link,
        ),
        Err(error) => check(
            id,
            label,
            Status::Fail,
            severity,
            format!("{label} failed its version check: {error}. {hint}"),
            settings_link,
        ),
    }
}

fn check_ffmpeg(ffmpeg: &ToolResult, ffprobe: &ToolResult) -> CheckResult {
    let mut missing = Vec::new();
    let mut broken = Vec::new();
    for (name, result) in [("FFmpeg", ffmpeg), ("ffprobe", ffprobe)] {
        match result {
            Ok(Some(_)) => {}
            Ok(None) => missing.push(format!("{name} was not found")),
            Err(error) => broken.push(format!("{name} failed its version check: {error}")),
        }
    }
    if !broken.is_empty() {
        // Installed but unusable still breaks remote URLs. Local files, their
        // thumbnails and metadata use the Rust path, so this is only a warning.
        check(
            "ffmpeg",
            "FFmpeg / ffprobe (optional)",
            Status::Fail,
            Severity::Warning,
            format!(
                "{} Local files, thumbnails and metadata use the built-in Rust engine; repair FFmpeg for remote URLs, unsupported features and forced-FFmpeg sessions.",
                broken.join("; ")
            ),
            "Settings > Playback",
        )
    } else if !missing.is_empty() {
        check(
            "ffmpeg",
            "FFmpeg / ffprobe (optional)",
            Status::Skip,
            Severity::Info,
            format!(
                "{} Local files, thumbnails and metadata use the built-in Rust engine; install FFmpeg for remote URLs, unsupported features and forced-FFmpeg sessions.",
                missing.join("; ")
            ),
            "Settings > Playback",
        )
    } else {
        check(
            "ffmpeg",
            "FFmpeg / ffprobe (optional)",
            Status::Pass,
            Severity::Info,
            "FFmpeg and ffprobe responded to their version checks; they are optional for local playback.",
            "Settings > Playback",
        )
    }
}

fn check_ytdlp(result: &ToolResult) -> CheckResult {
    tool_check(
        "yt_dlp",
        "yt-dlp",
        result,
        true,
        "Install yt-dlp or set its path to enable video URLs.",
        "Settings > YouTube",
    )
}

fn check_rqbit(result: &ToolResult) -> CheckResult {
    tool_check(
        "rqbit",
        "rqbit",
        result,
        true,
        "Install rqbit next to Nova or set NOVA_RQBIT to enable magnet links.",
        "Settings > Network",
    )
}

fn check_data_dirs(config: &HealthConfig, writable: &dyn HealthProbe) -> CheckResult {
    let paths = [
        ("The data root", config.data.root.as_path()),
        ("The artwork cache", config.artwork_root.as_path()),
        ("The torrent cache", config.torrent_root.as_path()),
    ];
    let blocked: Vec<&str> = paths
        .iter()
        .filter_map(|(label, path)| (!writable.writable(path)).then_some(*label))
        .collect();
    if blocked.is_empty() {
        check(
            "data_dirs",
            "Writable data folders",
            Status::Pass,
            Severity::Error,
            "All application data folders are writable.",
            "Settings > General",
        )
    } else {
        check(
            "data_dirs",
            "Writable data folders",
            Status::Fail,
            Severity::Error,
            format!(
                "{} is not writable; grant write access or choose a different data folder.",
                blocked.join(", ")
            ),
            "Settings > General",
        )
    }
}

fn check_library(status: &Result<LibraryStatus, String>) -> CheckResult {
    match status {
        Ok(LibraryStatus::Missing) => check(
            "library_db",
            "Library database",
            Status::Skip,
            Severity::Info,
            "No library database yet; it is created on the first library scan.",
            "Settings > Library",
        ),
        Ok(LibraryStatus::Healthy) => check(
            "library_db",
            "Library database",
            Status::Pass,
            Severity::Error,
            "Library integrity, quick and foreign-key checks passed.",
            "Settings > Library",
        ),
        Ok(LibraryStatus::Damaged(details)) => check(
            "library_db",
            "Library database",
            Status::Fail,
            Severity::Error,
            format!(
                "Library database reported {} integrity problem(s) ({}). Back up the library before running maintenance.",
                details.len(),
                details.first().map(String::as_str).unwrap_or("unknown")
            ),
            "Settings > Library",
        ),
        Err(error) => check(
            "library_db",
            "Library database",
            Status::Fail,
            Severity::Error,
            format!("Library database could not be checked: {error}."),
            "Settings > Library",
        ),
    }
}

fn check_artwork(status: &Result<ArtworkStatus, String>) -> CheckResult {
    match status {
        Ok(ArtworkStatus::Empty) => check(
            "artwork_cache",
            "Artwork cache",
            Status::Skip,
            Severity::Info,
            "No cached artwork yet.",
            "Settings > Library",
        ),
        Ok(ArtworkStatus::Ready { files, bytes }) => check(
            "artwork_cache",
            "Artwork cache",
            Status::Pass,
            Severity::Warning,
            format!("Artwork cache holds {files} thumbnail(s) using {bytes} bytes."),
            "Settings > Library",
        ),
        Ok(ArtworkStatus::OverLimit { bytes, limit }) => check(
            "artwork_cache",
            "Artwork cache",
            Status::Fail,
            Severity::Warning,
            format!("Artwork cache holds {bytes} bytes, above the {limit}-byte cap; old thumbnails will be evicted."),
            "Settings > Library",
        ),
        Err(error) => check(
            "artwork_cache",
            "Artwork cache",
            Status::Fail,
            Severity::Warning,
            format!("Artwork cache could not be inspected: {error}."),
            "Settings > Library",
        ),
    }
}

fn check_settings(text: &Result<Option<String>, String>) -> CheckResult {
    match text {
        Ok(None) => check(
            "settings",
            "Settings file",
            Status::Skip,
            Severity::Info,
            "No settings file yet; defaults are in use.",
            "Settings > General",
        ),
        Ok(Some(text)) => match serde_json::from_str::<settings::Settings>(text) {
            Ok(_) => check(
                "settings",
                "Settings file",
                Status::Pass,
                Severity::Error,
                "Settings parsed successfully.",
                "Settings > General",
            ),
            Err(_) => check(
                "settings",
                "Settings file",
                Status::Fail,
                Severity::Error,
                "Settings contains invalid JSON; defaults are in use. Back up the file and reset it in Settings.",
                "Settings > General",
            ),
        },
        Err(error) => check(
            "settings",
            "Settings file",
            Status::Fail,
            Severity::Error,
            format!("Settings could not be read: {error}. Check file permissions in Settings."),
            "Settings > General",
        ),
    }
}

fn check_portable(data: &portable_mode::DataPaths) -> CheckResult {
    match data.mode {
        portable_mode::Mode::Marker | portable_mode::Mode::Flag | portable_mode::Mode::Env => check(
            "portable_mode",
            "Portable mode",
            Status::Pass,
            Severity::Warning,
            "Portable data mode is active.",
            "Settings > General",
        ),
        portable_mode::Mode::Fallback => check(
            "portable_mode",
            "Portable mode",
            Status::Fail,
            Severity::Warning,
            "Portable mode was requested but the data folder was refused; the default folder is in use.",
            "Settings > General",
        ),
        portable_mode::Mode::Default => check(
            "portable_mode",
            "Portable mode",
            Status::Skip,
            Severity::Info,
            "Portable mode was not requested; the standard data folder is in use.",
            "Settings > General",
        ),
    }
}

/// Codecs Nova can play without but which improve compatibility.
const OPTIONAL_DECODERS: [&str; 8] = ["av1", "hevc", "vp9", "aac", "ac3", "eac3", "dts", "opus"];

fn check_codecs(decoders: &Result<Vec<String>, String>) -> CheckResult {
    match decoders {
        Ok(available) => {
            let known: BTreeSet<&str> = available.iter().map(String::as_str).collect();
            let missing: Vec<&str> = OPTIONAL_DECODERS
                .iter()
                .copied()
                .filter(|name| !known.contains(name))
                .collect();
            if missing.is_empty() {
                check(
                    "optional_codecs",
                    "Optional codecs",
                    Status::Pass,
                    Severity::Warning,
                    "FFmpeg reports all optional playback decoders.",
                    "Settings > Playback",
                )
            } else {
                check(
                    "optional_codecs",
                    "Optional codecs",
                    Status::Fail,
                    Severity::Warning,
                    format!(
                        "FFmpeg is missing optional decoders ({}); install a fuller FFmpeg build for those formats.",
                        missing.join(", ")
                    ),
                    "Settings > Playback",
                )
            }
        }
        Err(_) => check(
            "optional_codecs",
            "Optional codecs",
            Status::Skip,
            Severity::Info,
            "The FFmpeg decoder list was unavailable; optional codecs were not checked.",
            "Settings > Playback",
        ),
    }
}

/// Runs all checks once and aggregates them.
pub fn run_checks(probe: &dyn HealthProbe, config: &HealthConfig) -> HealthReport {
    let started = probe.now();
    let settings_text = probe.settings_text(&config.data.settings);
    let ffmpeg = probe.tool(Tool::Ffmpeg, TOOL_TIMEOUT);
    let ffprobe = probe.tool(Tool::Ffprobe, TOOL_TIMEOUT);
    let yt_dlp = probe.tool(Tool::YtDlp, TOOL_TIMEOUT);
    let rqbit = probe.tool(Tool::Rqbit, TOOL_TIMEOUT);
    let decoders = probe.decoders(TOOL_TIMEOUT);
    let library = probe.library(&config.data.database, TOOL_TIMEOUT);
    let artwork = probe.artwork(&config.artwork_root, TOOL_TIMEOUT);

    let checks = vec![
        check_ffmpeg(&ffmpeg, &ffprobe),
        check_ytdlp(&yt_dlp),
        check_rqbit(&rqbit),
        check_data_dirs(config, probe),
        check_library(&library),
        check_artwork(&artwork),
        check_settings(&settings_text),
        check_portable(&config.data),
        check_codecs(&decoders),
    ];
    let mut summary = HealthSummary::default();
    for result in &checks {
        match result.status {
            Status::Pass => summary.passed += 1,
            Status::Fail => {
                summary.failed += 1;
                match result.severity {
                    Severity::Error => summary.errors += 1,
                    Severity::Warning => summary.warnings += 1,
                    Severity::Info => {}
                }
            }
            Status::Skip => summary.skipped += 1,
        }
    }
    HealthReport {
        checks,
        summary,
        elapsed: probe.now().saturating_duration_since(started),
        checked_at: SystemTime::now(),
    }
}

/// Caches a report for `ttl`; `refresh` forces an uncached run.
pub struct HealthChecker {
    probe: Arc<dyn HealthProbe>,
    config: HealthConfig,
    ttl: Duration,
    cache: Mutex<Option<(Instant, HealthReport)>>,
}

impl HealthChecker {
    pub fn new(probe: Arc<dyn HealthProbe>, config: HealthConfig, ttl: Duration) -> Self {
        Self {
            probe,
            config,
            ttl,
            cache: Mutex::new(None),
        }
    }

    /// Production constructor. Probe calls are synchronous; startup callers
    /// should run `check` on a worker thread.
    pub fn system(ttl: Duration) -> Self {
        let probe = Arc::new(SystemProbe);
        let config = HealthConfig::from_env();
        Self::new(probe, config, ttl)
    }

    pub fn config(&self) -> &HealthConfig {
        &self.config
    }

    /// Return a fresh-enough report, rerunning only after the TTL expires.
    pub fn check(&self) -> HealthReport {
        let now = self.probe.now();
        let cache = self.cache.lock().unwrap_or_else(|error| error.into_inner());
        if let Some((checked_at, report)) = cache.as_ref() {
            if now
                .checked_duration_since(*checked_at)
                .is_some_and(|age| age < self.ttl)
            {
                return report.clone();
            }
        }
        drop(cache);
        self.refresh()
    }

    /// Run every check now and replace the cached report.
    pub fn refresh(&self) -> HealthReport {
        let report = run_checks(self.probe.as_ref(), &self.config);
        let mut cache = self.cache.lock().unwrap_or_else(|error| error.into_inner());
        *cache = Some((self.probe.now(), report.clone()));
        report
    }

    /// The last report, even if stale, without running any probe.
    pub fn cached(&self) -> Option<HealthReport> {
        self.cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .map(|(_, report)| report.clone())
    }
}

/// A bare tool name resolves through `PATH`; an explicit path must be a file.
fn installed_tool(path: PathBuf) -> Option<PathBuf> {
    if path.is_absolute() || path.components().count() > 1 {
        return path.is_file().then_some(path);
    }
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths).find_map(|dir| {
        let candidate = dir.join(&path);
        if candidate.is_file() {
            return Some(candidate);
        }
        if cfg!(windows) && candidate.extension().is_none() {
            let exe = candidate.with_extension("exe");
            if exe.is_file() {
                return Some(exe);
            }
        }
        None
    })
}

/// Real probes. Nothing in this type is used by unit tests.
pub struct SystemProbe;

impl HealthProbe for SystemProbe {
    fn tool(&self, tool: Tool, timeout: Duration) -> ToolResult {
        let (path, label, arg) = match tool {
            Tool::Ffmpeg => (installed_tool(probe::ffmpeg_path()), "FFmpeg", "-version"),
            Tool::Ffprobe => (installed_tool(probe::ffprobe_path()), "ffprobe", "-version"),
            Tool::YtDlp => (ytdlp::find_ytdlp(), "yt-dlp", "--version"),
            Tool::Rqbit => (torrent::find_rqbit(), "rqbit", "--version"),
        };
        let Some(path) = path else {
            return Ok(None);
        };
        let mut command = Command::new(&path);
        command.arg(arg);
        let output = probe::run_output(command, &format!("{label} version check"), timeout)
            .map_err(|error| error.to_string())?;
        if !output.status.success() {
            return Err(format!(
                "{label} exited with {} during its version check",
                output.status
            ));
        }
        let version = first_line(&output)?;
        Ok(Some(ToolInfo { path, version }))
    }

    fn decoders(&self, timeout: Duration) -> Result<Vec<String>, String> {
        let Some(ffmpeg) = installed_tool(probe::ffmpeg_path()) else {
            return Err("FFmpeg is not installed".into());
        };
        let mut command = Command::new(ffmpeg);
        command.args(["-hide_banner", "-decoders"]);
        let output = probe::run_output(command, "ffmpeg decoder list", timeout)
            .map_err(|error| error.to_string())?;
        if !output.status.success() {
            return Err(format!(
                "ffmpeg exited with {} while listing decoders",
                output.status
            ));
        }
        let mut names = BTreeSet::new();
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let mut parts = line.split_whitespace();
            let Some(flags) = parts.next() else { continue };
            if flags.len() != 6
                || !flags
                    .bytes()
                    .all(|byte| byte.is_ascii_uppercase() || byte == b'.')
            {
                continue;
            }
            if let Some(name) = parts.next() {
                names.insert(name.to_ascii_lowercase());
            }
        }
        Ok(names.into_iter().collect())
    }

    fn library(&self, database: &Path, timeout: Duration) -> Result<LibraryStatus, String> {
        if !database.is_file() {
            return Ok(LibraryStatus::Missing);
        }
        let database = database.to_path_buf();
        bounded(timeout, move || {
            let maintenance = library_maintenance::LibraryMaintenance::open_existing_with_timeout(
                &database,
                Duration::from_secs(2),
            )
            .map_err(|error| error.to_string())?;
            let report = maintenance.check().map_err(|error| error.to_string())?;
            if report.is_ok() {
                Ok(LibraryStatus::Healthy)
            } else {
                Ok(LibraryStatus::Damaged(
                    report
                        .issues
                        .iter()
                        .take(3)
                        .map(|issue| redact(&issue.detail))
                        .collect(),
                ))
            }
        })?
    }

    fn settings_text(&self, path: &Path) -> Result<Option<String>, String> {
        match fs::read_to_string(path) {
            Ok(text) => Ok(Some(text)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    }

    fn artwork(&self, root: &Path, timeout: Duration) -> Result<ArtworkStatus, String> {
        let root = root.to_path_buf();
        bounded(timeout, move || {
            let entries = match fs::read_dir(&root) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(ArtworkStatus::Empty)
                }
                Err(error) => return Err(error.to_string()),
            };
            let mut files = 0usize;
            let mut bytes = 0u64;
            for entry in entries {
                let entry = entry.map_err(|error| error.to_string())?;
                if entry.path().extension() != Some(OsStr::new("png")) {
                    continue;
                }
                if !entry
                    .file_type()
                    .map_err(|error| error.to_string())?
                    .is_file()
                {
                    continue;
                }
                files += 1;
                bytes = bytes
                    .saturating_add(entry.metadata().map_err(|error| error.to_string())?.len());
            }
            let limit = artwork::ArtworkLimits::default().max_cache_bytes;
            if bytes > limit {
                Ok(ArtworkStatus::OverLimit { bytes, limit })
            } else if files == 0 {
                Ok(ArtworkStatus::Empty)
            } else {
                Ok(ArtworkStatus::Ready { files, bytes })
            }
        })?
    }

    fn writable(&self, dir: &Path) -> bool {
        let Some(existing) = dir.ancestors().find(|path| path.exists()) else {
            return false;
        };
        let Ok(metadata) = fs::metadata(existing) else {
            return false;
        };
        if !metadata.is_dir() || metadata.permissions().readonly() {
            return false;
        }
        if !dir.exists() {
            return true;
        }
        fs::metadata(dir)
            .map(|metadata| metadata.is_dir() && !metadata.permissions().readonly())
            .unwrap_or(false)
    }

    fn config(&self) -> HealthConfig {
        HealthConfig::from_env()
    }

    fn now(&self) -> Instant {
        Instant::now()
    }
}

fn first_line(output: &Output) -> Result<String, String> {
    let bytes = if output.stdout.is_empty() {
        &output.stderr
    } else {
        &output.stdout
    };
    let text = String::from_utf8_lossy(bytes);
    let line = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default();
    let version = redact(line);
    (!version.is_empty())
        .then_some(version)
        .ok_or_else(|| "tool did not report a version".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use portable_mode::{DataPaths, Mode};
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FakeProbe {
        tools: BTreeMap<Tool, ToolResult>,
        decoders: Result<Vec<String>, String>,
        library: Result<LibraryStatus, String>,
        settings: Result<Option<String>, String>,
        artwork: Result<ArtworkStatus, String>,
        blocked: Vec<PathBuf>,
        config: HealthConfig,
        calls: AtomicUsize,
        clock: Mutex<Instant>,
    }

    fn test_data_paths() -> DataPaths {
        let root = PathBuf::from(r"C:\nova-test\data");
        DataPaths {
            settings: root.join("settings.json"),
            database: root.join("library.sqlite3"),
            cache: root.join("cache"),
            log: root.join("nova.log"),
            root,
            mode: Mode::Default,
            warning: None,
        }
    }

    impl FakeProbe {
        fn new() -> Self {
            let config = HealthConfig {
                data: test_data_paths(),
                artwork_root: PathBuf::from(r"C:\nova-test\artwork"),
                torrent_root: PathBuf::from(r"C:\nova-test\torrents"),
            };
            Self {
                tools: BTreeMap::from([
                    (Tool::Ffmpeg, ready("ffmpeg 7")),
                    (Tool::Ffprobe, ready("ffprobe 7")),
                ]),
                decoders: Ok(OPTIONAL_DECODERS
                    .iter()
                    .map(|name| (*name).to_owned())
                    .collect()),
                library: Ok(LibraryStatus::Missing),
                settings: Ok(None),
                artwork: Ok(ArtworkStatus::Empty),
                blocked: Vec::new(),
                config,
                calls: AtomicUsize::new(0),
                clock: Mutex::new(Instant::now()),
            }
        }

        fn advance(&self, by: Duration) {
            let mut clock = self.clock.lock().unwrap();
            *clock += by;
        }
    }

    impl HealthProbe for FakeProbe {
        fn tool(&self, tool: Tool, _timeout: Duration) -> ToolResult {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.tools.get(&tool).cloned().unwrap_or(Ok(None))
        }

        fn decoders(&self, _timeout: Duration) -> Result<Vec<String>, String> {
            self.decoders.clone()
        }

        fn library(&self, _database: &Path, _timeout: Duration) -> Result<LibraryStatus, String> {
            self.library.clone()
        }

        fn settings_text(&self, _path: &Path) -> Result<Option<String>, String> {
            self.settings.clone()
        }

        fn artwork(&self, _root: &Path, _timeout: Duration) -> Result<ArtworkStatus, String> {
            self.artwork.clone()
        }

        fn writable(&self, dir: &Path) -> bool {
            !self.blocked.iter().any(|blocked| blocked == dir)
        }

        fn config(&self) -> HealthConfig {
            self.config.clone()
        }

        fn now(&self) -> Instant {
            *self.clock.lock().unwrap()
        }
    }

    fn ready(version: &str) -> ToolResult {
        Ok(Some(ToolInfo {
            path: PathBuf::from("tool.exe"),
            version: version.into(),
        }))
    }

    fn formatter(result: &CheckResult) -> String {
        result.message.clone()
    }

    #[test]
    fn ffmpeg_check_passes_with_both_tools_and_skips_when_missing() {
        let pass = check_ffmpeg(&ready("ffmpeg 7"), &ready("ffprobe 7"));
        assert_eq!(pass.status, Status::Pass);
        let missing = check_ffmpeg(&ready("ffmpeg 7"), &Ok(None));
        assert_eq!(missing.status, Status::Skip);
        assert_eq!(missing.severity, Severity::Info);
        assert!(formatter(&missing).contains("ffprobe"));
        assert!(formatter(&missing).contains("Rust engine"));
        assert!(formatter(&missing).contains("remote URLs"));
        let neither = check_ffmpeg(&Ok(None), &Ok(None));
        assert_eq!(neither.status, Status::Skip);
        assert_eq!(neither.severity, Severity::Info);
        let broken = check_ffmpeg(&Err("ffmpeg timed out".into()), &ready("ffprobe 7"));
        assert_eq!(broken.status, Status::Fail);
        assert_eq!(broken.severity, Severity::Warning);
        assert!(formatter(&broken).contains("timed out"));
        assert!(formatter(&broken).contains("remote URLs"));
    }

    #[test]
    fn missing_ffmpeg_keeps_local_health_healthy_and_reports_the_remote_gap() {
        let mut probe = FakeProbe::new();
        probe.tools.insert(Tool::Ffmpeg, Ok(None));
        probe.tools.insert(Tool::Ffprobe, Ok(None));
        probe.decoders = Err("ffmpeg was not found".into());
        let report = run_checks(&probe, &probe.config);
        assert_eq!(report.summary.errors, 0);
        assert_eq!(report.suggested_exit_code(), 0);
        let ffmpeg = report
            .checks
            .iter()
            .find(|check| check.id == "ffmpeg")
            .expect("ffmpeg check");
        assert_eq!(ffmpeg.status, Status::Skip);
        assert!(formatter(ffmpeg).contains("remote URLs"));
        let codecs = report
            .checks
            .iter()
            .find(|check| check.id == "optional_codecs")
            .expect("codec check");
        assert_eq!(codecs.status, Status::Skip);
    }

    #[test]
    fn optional_tool_checks_cover_all_statuses() {
        for (check, label) in [
            (check_ytdlp(&ready("2026.01.01")), "yt-dlp"),
            (check_rqbit(&ready("rqbit 9")), "rqbit"),
        ] {
            assert_eq!(check.status, Status::Pass, "{label}");
            assert_eq!(check.severity, Severity::Warning, "{label}");
        }
        let absent = check_ytdlp(&Ok(None));
        assert_eq!(absent.status, Status::Skip);
        let broken = check_rqbit(&Err("rqbit exited early".into()));
        assert_eq!(broken.status, Status::Fail);
        assert!(formatter(&broken).contains("rqbit"));
    }

    #[test]
    fn data_dir_check_passes_when_writable_and_fails_when_blocked() {
        let probe = FakeProbe::new();
        let pass = check_data_dirs(&probe.config, &probe);
        assert_eq!(pass.status, Status::Pass);
        let blocked_probe = FakeProbe {
            blocked: vec![probe.config.artwork_root.clone()],
            ..FakeProbe::new()
        };
        let fail = check_data_dirs(&blocked_probe.config, &blocked_probe);
        assert_eq!(fail.status, Status::Fail);
        assert_eq!(fail.severity, Severity::Error);
        assert!(formatter(&fail).contains("artwork"));
    }

    #[test]
    fn library_check_covers_missing_healthy_damaged_and_error() {
        assert_eq!(
            check_library(&Ok(LibraryStatus::Missing)).status,
            Status::Skip
        );
        assert_eq!(
            check_library(&Ok(LibraryStatus::Healthy)).status,
            Status::Pass
        );
        let damaged = check_library(&Ok(LibraryStatus::Damaged(vec!["row 7 broken".into()])));
        assert_eq!(damaged.status, Status::Fail);
        assert_eq!(damaged.severity, Severity::Error);
        assert!(formatter(&damaged).contains("row 7 broken"));
        let error = check_library(&Err("database is locked".into()));
        assert_eq!(error.status, Status::Fail);
        assert!(formatter(&error).contains("locked"));
    }

    #[test]
    fn artwork_check_covers_empty_ready_over_limit_and_error() {
        assert_eq!(
            check_artwork(&Ok(ArtworkStatus::Empty)).status,
            Status::Skip
        );
        let ready = check_artwork(&Ok(ArtworkStatus::Ready {
            files: 3,
            bytes: 512,
        }));
        assert_eq!(ready.status, Status::Pass);
        let over = check_artwork(&Ok(ArtworkStatus::OverLimit {
            bytes: 900,
            limit: 800,
        }));
        assert_eq!(over.status, Status::Fail);
        assert_eq!(over.severity, Severity::Warning);
        let broken = check_artwork(&Err("permission denied".into()));
        assert_eq!(broken.status, Status::Fail);
    }

    #[test]
    fn settings_check_covers_missing_valid_invalid_and_unreadable() {
        assert_eq!(check_settings(&Ok(None)).status, Status::Skip);
        let valid = check_settings(&Ok(Some(r#"{"volume":0.5}"#.into())));
        assert_eq!(valid.status, Status::Pass);
        let invalid = check_settings(&Ok(Some("{not json".into())));
        assert_eq!(invalid.status, Status::Fail);
        assert_eq!(invalid.severity, Severity::Error);
        assert!(!formatter(&invalid).contains("not json"));
        let unreadable = check_settings(&Err("access denied".into()));
        assert_eq!(unreadable.status, Status::Fail);
    }

    #[test]
    fn portable_check_covers_active_fallback_and_default() {
        let mut data = test_data_paths();
        for mode in [Mode::Marker, Mode::Flag, Mode::Env] {
            data.mode = mode;
            assert_eq!(check_portable(&data).status, Status::Pass);
        }
        data.mode = Mode::Fallback;
        let fallback = check_portable(&data);
        assert_eq!(fallback.status, Status::Fail);
        assert_eq!(fallback.severity, Severity::Warning);
        assert_ne!(fallback.settings_link, "");
        data.mode = Mode::Default;
        assert_eq!(check_portable(&data).status, Status::Skip);
    }

    #[test]
    fn codec_check_covers_pass_missing_and_unavailable() {
        assert_eq!(
            check_codecs(&Ok(OPTIONAL_DECODERS.iter().map(|n| (*n).into()).collect())).status,
            Status::Pass
        );
        let missing = check_codecs(&Ok(vec!["h264".into(), "aac".into()]));
        assert_eq!(missing.status, Status::Fail);
        assert_eq!(missing.severity, Severity::Warning);
        assert!(formatter(&missing).contains("hevc"));
        assert_eq!(
            check_codecs(&Err("no decoder list".into())).status,
            Status::Skip
        );
    }

    #[test]
    fn summary_and_exit_code_aggregate_all_checks() {
        let mut probe = FakeProbe::new();
        probe.tools.insert(Tool::Ffmpeg, ready("ffmpeg 7"));
        probe.tools.insert(Tool::Ffprobe, ready("ffprobe 7"));
        probe.tools.insert(Tool::YtDlp, Ok(None));
        probe.library = Ok(LibraryStatus::Damaged(vec!["damage".into()]));
        probe.artwork = Ok(ArtworkStatus::OverLimit {
            bytes: 900,
            limit: 800,
        });
        let report = run_checks(&probe, &probe.config);
        assert_eq!(report.checks.len(), 9);
        assert_eq!(report.summary.failed, 2);
        assert_eq!(report.summary.errors, 1);
        assert_eq!(report.summary.warnings, 1);
        assert!(report.summary.skipped >= 3);
        assert_eq!(report.suggested_exit_code(), 2);
        assert!(!report.is_healthy());

        let healthy = run_checks(&FakeProbe::new(), &probe.config);
        assert_eq!(healthy.suggested_exit_code(), 0);
        assert!(healthy.is_healthy());

        let degraded_probe = FakeProbe {
            artwork: Ok(ArtworkStatus::OverLimit {
                bytes: 900,
                limit: 800,
            }),
            ..FakeProbe::new()
        };
        let degraded = run_checks(&degraded_probe, &degraded_probe.config);
        assert_eq!(degraded.suggested_exit_code(), 1);
    }

    #[test]
    fn bounded_work_times_out() {
        let started = Instant::now();
        let result = bounded(Duration::from_millis(1), || {
            thread::sleep(Duration::from_millis(50));
            7
        });
        assert!(matches!(result, Err(error) if error.contains("timed out")));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn cache_hits_expire_and_refresh_forces_a_rerun() {
        let probe = Arc::new(FakeProbe::new());
        let checker =
            HealthChecker::new(probe.clone(), probe.config.clone(), Duration::from_secs(5));
        let first = checker.check();
        let calls = probe.calls.load(Ordering::SeqCst);
        assert!(calls > 0);
        let cached = checker.check();
        assert_eq!(cached.summary, first.summary);
        assert_eq!(probe.calls.load(Ordering::SeqCst), calls);
        assert!(checker.cached().is_some());
        probe.advance(Duration::from_secs(6));
        checker.check();
        assert!(probe.calls.load(Ordering::SeqCst) > calls);
        let after_expiry = probe.calls.load(Ordering::SeqCst);
        checker.refresh();
        assert_eq!(probe.calls.load(Ordering::SeqCst), after_expiry + 4);
    }

    #[test]
    fn messages_never_carry_urls_or_secrets() {
        let secret = "https://user:token@example.test/watch?key=secret";
        let probe = FakeProbe {
            tools: BTreeMap::from([
                (Tool::Ffmpeg, ready("ffmpeg 7")),
                (Tool::Ffprobe, ready("ffprobe 7")),
                (Tool::YtDlp, Err(format!("magnet:?xt=urn:btih:{secret}"))),
            ]),
            library: Err(format!("could not open {secret}")),
            settings: Err(format!("could not read {secret}")),
            ..FakeProbe::new()
        };
        let report = run_checks(&probe, &probe.config);
        for check in &report.checks {
            assert!(!check.message.contains("example.test"), "{}", check.message);
            assert!(!check.message.contains("token"), "{}", check.message);
            assert!(!check.message.contains("secret"), "{}", check.message);
            assert!(!check.message.contains("://"), "{}", check.message);
            assert!(!check.message.is_empty());
            assert!(!check.settings_link.is_empty());
        }
        assert_eq!(redact(secret), "<redacted URL>");
    }
}

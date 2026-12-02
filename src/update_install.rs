//! UI-free update download and install plan.
//!
//! Turns an [`crate::update_check::UpdatePlan`] into a download plan and an
//! install plan: where bytes go, how a partial file resumes, what is verified
//! before a rename, and which arguments an installer would receive. It never
//! creates a file, sends a request, extracts an archive, starts a process or
//! loads GPUI. The host owns the clock, disk, transport and every side effect.
//!
//! Paths intentionally keep the `%LOCALAPPDATA%` placeholder: the host expands
//! it, so this module never reads the environment or guesses a drive letter.

use std::fmt::{self, Write as FmtWrite};

use sha2::{Digest, Sha256};

use crate::update_check::{
    self, digest_matches, expected_digest, parse_sha256sums, Arch, AssetKind, Os,
    ReleasePreference, UpdateError, UpdatePlan, Version,
};

/// Root for all staged update bytes; `%LOCALAPPDATA%` is expanded by the host.
pub const UPDATE_ROOT: &str = r"%LOCALAPPDATA%\nova-player\updates";
/// Suffix of an in-progress download. The final name is only published by a
/// rename after size and SHA256 checks pass.
pub const PARTIAL_SUFFIX: &str = ".part";
/// `MinVersion=10.0` in `installer/nova.iss`.
pub const MIN_OS_MAJOR: u64 = 10;
/// Only the published `x64compatible` build can be updated in place.
pub const SUPPORTED_ARCH: Arch = Arch::X64;
/// Inno Setup switches: no wizard, no automatic reboot, no user cancellation
/// during a silent upgrade. Other switches are never added from input data.
pub const SETUP_ARGS: &[&str] = &["/SILENT", "/NORESTART", "/NOCANCEL"];
/// `{autopf}\Nova Player` with `PrivilegesRequired=lowest` resolves here.
pub const SETUP_DIR: &str = r"%LOCALAPPDATA%\Programs\Nova Player";
pub const PORTABLE_EXE: &str = "nova-player.exe";
/// Archive plus extracted copy plus room for temporary files.
pub const PORTABLE_SIZE_FACTOR: u64 = 3;
const MAX_RETRY_DELAY_MS: u64 = 2_000;
const MAX_FILE_NAME_BYTES: usize = 255;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallError {
    NoUpdate,
    NoSuitableAsset,
    ChannelBlocked,
    SkippedVersion,
    ConfirmationRequired,
    UnsupportedOs,
    UnsupportedArch,
    InsufficientDiskSpace { required: u64 },
    InvalidUrl,
    ForeignUrl,
    UrlMismatch,
    UnsafeName,
    UnsafeArchiveEntry,
    MissingChecksums,
    CorruptChecksums,
    MissingChecksum,
    ChecksumMismatch,
    SizeMismatch,
    HttpStatus { status: u16 },
    Transport,
    RetryExhausted,
}

impl fmt::Display for InstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::NoUpdate => "there is no update to install",
            Self::NoSuitableAsset => "the release has no asset for this target",
            Self::ChannelBlocked => "prereleases are disabled for this channel",
            Self::SkippedVersion => "this version was skipped by the user",
            Self::ConfirmationRequired => "installation requires explicit confirmation",
            Self::UnsupportedOs => "this Windows version is too old for the installer",
            Self::UnsupportedArch => "no update build exists for this architecture",
            Self::InsufficientDiskSpace { required } => {
                return write!(f, "not enough free disk space ({required} bytes required)")
            }
            Self::InvalidUrl => "download URL is not an absolute https URL",
            Self::ForeignUrl => "download URL host is not allowed",
            Self::UrlMismatch => "download URL does not name the planned asset",
            Self::UnsafeName => "file name is not safe to stage",
            Self::UnsafeArchiveEntry => "archive entry escapes the extraction root",
            Self::MissingChecksums => "release has no SHA256SUMS asset",
            Self::CorruptChecksums => "SHA256SUMS is malformed",
            Self::MissingChecksum => "SHA256SUMS has no entry for the asset",
            Self::ChecksumMismatch => "downloaded bytes do not match SHA256SUMS",
            Self::SizeMismatch => "downloaded size does not match the release asset",
            Self::HttpStatus { status } => return write!(f, "download returned HTTP {status}"),
            Self::Transport => "download request failed",
            Self::RetryExhausted => "download retries were exhausted",
        };
        f.write_str(text)
    }
}

impl std::error::Error for InstallError {}

// ------------------------------------------------------------------ policy

/// All environment facts are injected; none are read from the host here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Environment {
    pub os: Os,
    pub arch: Arch,
    pub os_major: u64,
    pub os_minor: u64,
    pub free_bytes: u64,
}

impl Environment {
    pub fn windows(major: u64, minor: u64, free_bytes: u64) -> Self {
        Self {
            os: Os::Windows,
            arch: SUPPORTED_ARCH,
            os_major: major,
            os_minor: minor,
            free_bytes,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallPolicy {
    pub channel: ReleasePreference,
    pub ignored_versions: Vec<String>,
    /// Installation is impossible until the caller reports explicit consent.
    pub user_confirmed: bool,
    pub launch_after_install: bool,
}

impl Default for InstallPolicy {
    fn default() -> Self {
        Self {
            channel: ReleasePreference::StableOnly,
            ignored_versions: Vec::new(),
            user_confirmed: false,
            launch_after_install: false,
        }
    }
}

/// Facts the host supplies in addition to the inspection `UpdatePlan`.
#[derive(Debug, Clone, Copy)]
pub struct PlanContext<'a> {
    pub policy: &'a InstallPolicy,
    pub environment: Environment,
    pub checksums_text: &'a str,
    pub archive_entries: &'a [String],
    /// Length of an existing `.part` file, if any.
    pub partial_bytes: Option<u64>,
}

fn is_skipped(version: &Version, ignored: &[String]) -> bool {
    let canonical = version.canonical();
    ignored
        .iter()
        .any(|v| v.trim().trim_start_matches(['v', 'V']) == canonical)
}

fn check_environment(env: Environment) -> Result<(), InstallError> {
    if env.os != Os::Windows || (env.os_major, env.os_minor) < (MIN_OS_MAJOR, 0) {
        return Err(InstallError::UnsupportedOs);
    }
    if env.arch != SUPPORTED_ARCH {
        return Err(InstallError::UnsupportedArch);
    }
    Ok(())
}

fn required_bytes(size: u64, kind: AssetKind) -> u64 {
    match kind {
        AssetKind::PortableZip => size.saturating_mul(PORTABLE_SIZE_FACTOR),
        _ => size,
    }
}

// -------------------------------------------------------------------- paths

fn safe_file_name(name: &str) -> Result<&str, InstallError> {
    if name.is_empty()
        || name.len() > MAX_FILE_NAME_BYTES
        || name != name.trim()
        || name == "."
        || name == ".."
        || name
            .chars()
            .any(|c| c.is_control() || r#"\/:*?"<>|%"#.contains(c))
    {
        return Err(InstallError::UnsafeName);
    }
    Ok(name)
}

fn url_file_name(url: &str) -> Option<&str> {
    let before_query = url.split(['?', '#']).next()?;
    let name = before_query.rsplit('/').next()?;
    (!name.is_empty()).then_some(name)
}

fn classify_url_error(error: UpdateError) -> InstallError {
    match error {
        UpdateError::ForeignHost => InstallError::ForeignUrl,
        _ => InstallError::InvalidUrl,
    }
}

fn validate_asset_url(url: &str, name: &str) -> Result<(), InstallError> {
    update_check::validate_download_url(url).map_err(classify_url_error)?;
    match url_file_name(url) {
        Some(actual) if actual.eq_ignore_ascii_case(name) => Ok(()),
        _ => Err(InstallError::UrlMismatch),
    }
}

fn validate_checksums_url(url: &str) -> Result<&str, InstallError> {
    update_check::validate_download_url(url).map_err(classify_url_error)?;
    let name = url_file_name(url).ok_or(InstallError::InvalidUrl)?;
    safe_file_name(name)?;
    if !name.to_ascii_lowercase().starts_with("sha256sums") {
        return Err(InstallError::UrlMismatch);
    }
    Ok(name)
}

fn version_dir(version: &Version) -> String {
    format!("{UPDATE_ROOT}\\{}", version.canonical())
}

// --------------------------------------------------------------- checksums

/// Parse SHA256SUMS and return the lowercase digest for `name`. Both the file
/// name and the hex digits are matched case-insensitively.
pub fn verify_checksums(text: &str, name: &str) -> Result<String, InstallError> {
    let sums = parse_sha256sums(text).map_err(|_| InstallError::CorruptChecksums)?;
    expected_digest(&sums, name)
        .map(str::to_owned)
        .map_err(|_| InstallError::MissingChecksum)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Host-side gate before `.part` is renamed into its final name. `bytes` is the
/// complete file: existing partial bytes followed by the fetched range.
pub fn verify_payload(bytes: &[u8], download: &DownloadPlan) -> Result<(), InstallError> {
    if bytes.len() as u64 != download.expected_size {
        return Err(InstallError::SizeMismatch);
    }
    if !digest_matches(&download.expected_sha256, &sha256_hex(bytes)) {
        return Err(InstallError::ChecksumMismatch);
    }
    Ok(())
}

/// A hash/checksum failure is terminal; only transport and transient HTTP
/// failures may be retried. Nothing here deletes bytes or installs anything.
pub fn failure_action(error: &InstallError) -> FailureAction {
    match error {
        InstallError::Transport
        | InstallError::HttpStatus {
            status: 429 | 500..=599,
        } => FailureAction::Retry,
        _ => FailureAction::Abort,
    }
}

// ------------------------------------------------------------------- result

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadPlan {
    pub url: String,
    pub destination: String,
    pub partial_path: String,
    /// Bytes already present in `partial_path`; zero starts a fresh download.
    /// Equal to `expected_size` means "verify the local file, skip the network".
    pub resume_from: u64,
    pub expected_size: u64,
    /// Lowercase hex digest from SHA256SUMS.
    pub expected_sha256: String,
    pub checksums_url: String,
    pub checksums_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedEntry {
    pub name: String,
    pub destination: String,
    pub is_dir: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallKind {
    Setup {
        executable: String,
        args: Vec<String>,
        /// Quoted executable followed by the fixed switches above.
        command_line: String,
    },
    Portable {
        archive: String,
        extraction_root: String,
        /// Names supplied by the host. The host must re-run [`plan_extraction`]
        /// on the real archive's names before writing any entry.
        entries: Vec<PlannedEntry>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchPlan {
    pub executable: String,
    pub working_dir: String,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallPlan {
    pub kind: InstallKind,
    pub launch: Option<LaunchPlan>,
    pub rollback: &'static str,
}

pub const SETUP_ROLLBACK: &str = "Run unins000.exe /SILENT from the install directory or use Settings > Apps; staged downloads stay under the updates folder until cleanup.";
pub const PORTABLE_ROLLBACK: &str = "Restore the previous portable folder, then remove the newly extracted version folder; staged downloads stay under the updates folder until cleanup.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedUpdate {
    pub version: String,
    pub download: DownloadPlan,
    pub install: InstallPlan,
}

/// Validate everything and describe the work, without doing any of it.
pub fn plan_update(
    plan: &UpdatePlan,
    ctx: &PlanContext<'_>,
) -> Result<PreparedUpdate, InstallError> {
    if !plan.update_available {
        return Err(InstallError::NoUpdate);
    }
    let Some(asset) = plan.asset.as_ref() else {
        return Err(InstallError::NoSuitableAsset);
    };
    if plan.latest.is_prerelease() && ctx.policy.channel == ReleasePreference::StableOnly {
        return Err(InstallError::ChannelBlocked);
    }
    if is_skipped(&plan.latest, &ctx.policy.ignored_versions) {
        return Err(InstallError::SkippedVersion);
    }
    check_environment(ctx.environment)?;
    if !ctx.policy.user_confirmed {
        return Err(InstallError::ConfirmationRequired);
    }

    let asset_name = safe_file_name(&asset.name)?;
    validate_asset_url(&asset.url, asset_name)?;
    let checksums_url = plan
        .checksums_url
        .as_deref()
        .ok_or(InstallError::MissingChecksums)?;
    let checksums_name = validate_checksums_url(checksums_url)?;
    let expected_sha256 = verify_checksums(ctx.checksums_text, asset_name)?;

    let required = required_bytes(asset.size, asset.kind);
    if ctx.environment.free_bytes < required {
        return Err(InstallError::InsufficientDiskSpace { required });
    }
    let resume_from = match ctx.partial_bytes {
        Some(bytes) if bytes > asset.size => return Err(InstallError::SizeMismatch),
        Some(bytes) => bytes,
        None => 0,
    };

    let dir = version_dir(&plan.latest);
    let destination = format!("{dir}\\{asset_name}");
    let download = DownloadPlan {
        url: asset.url.clone(),
        destination: destination.clone(),
        partial_path: format!("{destination}{PARTIAL_SUFFIX}"),
        resume_from,
        expected_size: asset.size,
        expected_sha256,
        checksums_url: checksums_url.to_owned(),
        checksums_path: format!("{dir}\\{checksums_name}"),
    };

    let install = match asset.kind {
        AssetKind::SetupExe => {
            let args: Vec<String> = SETUP_ARGS.iter().map(|arg| (*arg).to_owned()).collect();
            InstallPlan {
                kind: InstallKind::Setup {
                    executable: destination.clone(),
                    command_line: command_line(&destination, &args)?,
                    args,
                },
                launch: ctx.policy.launch_after_install.then(|| LaunchPlan {
                    executable: format!("{SETUP_DIR}\\{PORTABLE_EXE}"),
                    working_dir: SETUP_DIR.to_owned(),
                    args: Vec::new(),
                }),
                rollback: SETUP_ROLLBACK,
            }
        }
        AssetKind::PortableZip => {
            let extraction_root = format!("{dir}\\extracted");
            let entries = plan_extraction(&extraction_root, ctx.archive_entries)?;
            InstallPlan {
                kind: InstallKind::Portable {
                    archive: destination,
                    extraction_root: extraction_root.clone(),
                    entries,
                },
                launch: ctx.policy.launch_after_install.then(|| LaunchPlan {
                    executable: format!("{extraction_root}\\{PORTABLE_EXE}"),
                    working_dir: extraction_root,
                    args: Vec::new(),
                }),
                rollback: PORTABLE_ROLLBACK,
            }
        }
        AssetKind::PortableTarGz => return Err(InstallError::UnsupportedOs),
        AssetKind::Checksums => return Err(InstallError::NoSuitableAsset),
    };

    Ok(PreparedUpdate {
        version: plan.latest.canonical(),
        download,
        install,
    })
}

/// Reject absolute paths, drive prefixes, alternate data streams, `.`/`..`
/// segments and separators that could escape `root`.
pub fn plan_extraction(root: &str, names: &[String]) -> Result<Vec<PlannedEntry>, InstallError> {
    let mut entries = Vec::with_capacity(names.len());
    for name in names {
        let trimmed = name.trim_end_matches(['/', '\\']);
        if trimmed.is_empty() || trimmed.starts_with(['/', '\\']) {
            return Err(InstallError::UnsafeArchiveEntry);
        }
        let bytes = trimmed.as_bytes();
        if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
            return Err(InstallError::UnsafeArchiveEntry);
        }
        let mut parts = Vec::new();
        for part in trimmed.split(['/', '\\']) {
            if part.is_empty()
                || part == "."
                || part == ".."
                || part.contains(':')
                || part.chars().any(char::is_control)
            {
                return Err(InstallError::UnsafeArchiveEntry);
            }
            parts.push(part);
        }
        entries.push(PlannedEntry {
            name: name.clone(),
            destination: format!("{root}\\{}", parts.join("\\")),
            is_dir: trimmed.len() != name.len(),
        });
    }
    Ok(entries)
}

fn command_line(executable: &str, args: &[String]) -> Result<String, InstallError> {
    if !valid_token(executable) {
        return Err(InstallError::UnsafeName);
    }
    let mut line = format!("\"{executable}\"");
    for arg in args {
        if !valid_token(arg) {
            return Err(InstallError::UnsafeName);
        }
        line.push(' ');
        line.push_str(arg);
    }
    Ok(line)
}

fn valid_token(token: &str) -> bool {
    !token.is_empty() && token == token.trim() && !token.chars().any(|c| c.is_control() || c == '"')
}

// ------------------------------------------------------------- transport

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchRequest {
    pub url: String,
    pub resume_from: u64,
    /// Bytes expected in this response: the remaining part of the asset.
    pub expected_len: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchResponse {
    pub status: u16,
    /// Only the requested byte range, with no headers or redirect following.
    pub body: Vec<u8>,
}

/// Injected download boundary. Implementations must not follow redirects and
/// must not leak URLs or headers through errors.
pub trait DownloadTransport {
    fn fetch(&self, request: &FetchRequest) -> Result<FetchResponse, String>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchError {
    Canceled,
    Failed(InstallError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureAction {
    Retry,
    Abort,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryDecision {
    Retry { attempt: u32, delay_ms: u64 },
    Stop,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryPolicy {
    pub max_attempts: u32,
    pub base_delay_ms: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            base_delay_ms: 100,
        }
    }
}

impl RetryPolicy {
    pub fn delay_ms(&self, attempt: u32) -> u64 {
        let factor = 1_u64.checked_shl(attempt.min(16)).unwrap_or(u64::MAX);
        self.base_delay_ms
            .saturating_mul(factor)
            .min(MAX_RETRY_DELAY_MS)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DownloadControl {
    canceled: bool,
    attempts: u32,
}

impl DownloadControl {
    pub fn cancel(&mut self) {
        self.canceled = true;
    }

    pub fn is_canceled(&self) -> bool {
        self.canceled
    }

    pub fn attempts(&self) -> u32 {
        self.attempts
    }

    fn begin_attempt(&mut self) {
        self.attempts = self.attempts.saturating_add(1);
    }
}

pub fn retry_after(
    error: &InstallError,
    control: &DownloadControl,
    policy: &RetryPolicy,
) -> RetryDecision {
    let attempts = control.attempts();
    if control.is_canceled()
        || failure_action(error) == FailureAction::Abort
        || attempts >= policy.max_attempts
    {
        return RetryDecision::Stop;
    }
    RetryDecision::Retry {
        attempt: attempts.saturating_add(1),
        delay_ms: policy.delay_ms(attempts),
    }
}

/// Fetch only the remaining range. Retry delays are reported by
/// [`retry_after`] but never slept here; the host owns waiting and file I/O.
pub fn fetch_bytes(
    transport: &dyn DownloadTransport,
    request: &FetchRequest,
    control: &mut DownloadControl,
    policy: &RetryPolicy,
) -> Result<Vec<u8>, FetchError> {
    loop {
        if control.is_canceled() {
            return Err(FetchError::Canceled);
        }
        if control.attempts() >= policy.max_attempts {
            return Err(FetchError::Failed(InstallError::RetryExhausted));
        }
        control.begin_attempt();
        match transport.fetch(request) {
            Ok(response) if (200..300).contains(&response.status) => {
                if response.body.len() as u64 != request.expected_len {
                    return Err(FetchError::Failed(InstallError::SizeMismatch));
                }
                return Ok(response.body);
            }
            Ok(response) => {
                let error = InstallError::HttpStatus {
                    status: response.status,
                };
                if retry_after(&error, control, policy) == RetryDecision::Stop {
                    return Err(FetchError::Failed(error));
                }
            }
            Err(_) => {
                // Transport errors are deliberately dropped: they can contain
                // URLs, headers or cookies supplied by the implementation.
                if retry_after(&InstallError::Transport, control, policy) == RetryDecision::Stop {
                    return Err(FetchError::Failed(InstallError::Transport));
                }
            }
        }
    }
}

// --------------------------------------------------------------- progress

/// All times are host-supplied milliseconds; no clock is read here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub received: u64,
    pub total: u64,
    pub started_ms: u64,
    pub now_ms: u64,
}

impl Progress {
    pub fn remaining(&self) -> u64 {
        self.total.saturating_sub(self.received)
    }

    pub fn percent(&self) -> u32 {
        if self.total == 0 {
            return 100;
        }
        let ratio = (self.received as u128 * 100) / self.total as u128;
        ratio.min(100) as u32
    }

    /// `None` until there is a measurable rate; zero once complete.
    pub fn eta_ms(&self) -> Option<u64> {
        let remaining = self.remaining();
        if remaining == 0 {
            return Some(0);
        }
        let elapsed = self.now_ms.saturating_sub(self.started_ms);
        if elapsed == 0 || self.received == 0 {
            return None;
        }
        let eta = remaining as u128 * elapsed as u128 / self.received as u128;
        Some(u64::try_from(eta).unwrap_or(u64::MAX))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update_check::{AssetKind, PlannedAsset};
    use std::cell::Cell;

    const HOST: &str = "https://github.com/mheci/nova-player/releases/download";
    const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn asset(kind: AssetKind, name: &str, size: u64, url: &str) -> PlannedAsset {
        PlannedAsset {
            name: name.to_owned(),
            url: url.to_owned(),
            size,
            kind,
        }
    }

    fn plan(kind: AssetKind, name: &str, version: &str) -> UpdatePlan {
        UpdatePlan {
            current: Version::parse("0.2.0").unwrap(),
            latest: Version::parse(version).unwrap(),
            update_available: true,
            tag: format!("v{version}"),
            release_page: format!("https://github.com/mheci/nova-player/releases/tag/v{version}"),
            asset: Some(asset(
                kind,
                name,
                1_000,
                &format!("{HOST}/v{version}/{name}"),
            )),
            checksums_url: Some(format!("{HOST}/v{version}/SHA256SUMS.txt")),
        }
    }

    fn checksums(name: &str, digest: &str) -> String {
        format!(
            "{}  {}\n",
            digest.to_ascii_uppercase(),
            name.to_ascii_uppercase()
        )
    }

    fn environment(free_bytes: u64) -> Environment {
        Environment::windows(11, 0, free_bytes)
    }

    fn context<'a>(
        policy: &'a InstallPolicy,
        environment: Environment,
        sums: &'a str,
        entries: &'a [String],
        partial: Option<u64>,
    ) -> PlanContext<'a> {
        PlanContext {
            policy,
            environment,
            checksums_text: sums,
            archive_entries: entries,
            partial_bytes: partial,
        }
    }

    fn confirmed() -> InstallPolicy {
        InstallPolicy {
            user_confirmed: true,
            ..InstallPolicy::default()
        }
    }

    struct FakeTransport {
        calls: Cell<usize>,
        fail_times: usize,
        status: u16,
    }

    impl FakeTransport {
        fn fail_times(count: usize) -> Self {
            Self {
                calls: Cell::new(0),
                fail_times: count,
                status: 200,
            }
        }
    }

    impl DownloadTransport for FakeTransport {
        fn fetch(&self, request: &FetchRequest) -> Result<FetchResponse, String> {
            let call = self.calls.get();
            self.calls.set(call + 1);
            if call < self.fail_times {
                return Err("https://secret.invalid/token".to_owned());
            }
            Ok(FetchResponse {
                status: self.status,
                body: vec![b'x'; request.expected_len as usize],
            })
        }
    }

    #[test]
    fn hash_match_and_mismatch_are_case_insensitive() {
        let actual = sha256_hex(b"abc");
        assert_eq!(
            actual,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let download = DownloadPlan {
            url: String::new(),
            destination: String::new(),
            partial_path: String::new(),
            resume_from: 0,
            expected_size: 3,
            expected_sha256: actual.to_ascii_uppercase(),
            checksums_url: String::new(),
            checksums_path: String::new(),
        };
        assert_eq!(verify_payload(b"abc", &download), Ok(()));
        assert_eq!(
            verify_payload(b"abcd", &download),
            Err(InstallError::SizeMismatch)
        );
        assert_eq!(
            verify_payload(b"abd", &download),
            Err(InstallError::ChecksumMismatch)
        );
        assert_eq!(
            failure_action(&InstallError::ChecksumMismatch),
            FailureAction::Abort
        );
        assert_eq!(
            failure_action(&InstallError::Transport),
            FailureAction::Retry
        );
    }

    #[test]
    fn checksums_are_parsed_and_looked_up_case_insensitively() {
        let sums = checksums("NovaPlayer-0.3.0.zip", DIGEST);
        assert_eq!(
            verify_checksums(&sums, "novaplayer-0.3.0.ZIP"),
            Ok(DIGEST.to_owned())
        );
        assert_eq!(
            verify_checksums(&sums, "other.zip"),
            Err(InstallError::MissingChecksum)
        );
        assert_eq!(
            verify_checksums("not a checksum file", "a.zip"),
            Err(InstallError::CorruptChecksums)
        );
        let policy = confirmed();
        let prepared = plan_update(
            &plan(AssetKind::PortableZip, "NovaPlayer-0.3.0.zip", "0.3.0"),
            &context(&policy, environment(3_000), &sums, &[], None),
        )
        .unwrap();
        assert_eq!(prepared.download.expected_sha256, DIGEST);
    }

    #[test]
    fn foreign_and_mismatched_urls_are_rejected() {
        let sums = checksums("NovaPlayer-0.3.0.zip", DIGEST);
        let policy = confirmed();
        let ctx = context(&policy, environment(10_000), &sums, &[], None);
        let fresh = || plan(AssetKind::PortableZip, "NovaPlayer-0.3.0.zip", "0.3.0");
        let mut candidate = fresh();

        candidate.asset.as_mut().unwrap().url = "https://evil.example/a.zip".into();
        assert_eq!(plan_update(&candidate, &ctx), Err(InstallError::ForeignUrl));
        candidate.asset.as_mut().unwrap().url = "http://github.com/a.zip".into();
        assert_eq!(plan_update(&candidate, &ctx), Err(InstallError::InvalidUrl));
        candidate = fresh();
        candidate.asset.as_mut().unwrap().url = format!("{HOST}/v0.3.0/Other.zip");
        assert_eq!(
            plan_update(&candidate, &ctx),
            Err(InstallError::UrlMismatch)
        );
        candidate = fresh();
        candidate.checksums_url = Some("https://evil.example/SHA256SUMS.txt".into());
        assert_eq!(plan_update(&candidate, &ctx), Err(InstallError::ForeignUrl));
        candidate = fresh();
        candidate.checksums_url = None;
        assert_eq!(
            plan_update(&candidate, &ctx),
            Err(InstallError::MissingChecksums)
        );
    }

    #[test]
    fn disk_space_and_partial_resume_are_planned() {
        let sums = checksums("NovaPlayer-Setup-0.3.0.exe", DIGEST);
        let policy = confirmed();
        let name = "NovaPlayer-Setup-0.3.0.exe";
        let setup = plan(AssetKind::SetupExe, name, "0.3.0");
        assert_eq!(
            plan_update(
                &setup,
                &context(&policy, environment(999), &sums, &[], None)
            ),
            Err(InstallError::InsufficientDiskSpace { required: 1_000 })
        );
        let prepared = plan_update(
            &setup,
            &context(&policy, environment(1_000), &sums, &[], Some(250)),
        )
        .unwrap();
        assert_eq!(prepared.download.resume_from, 250);
        assert_eq!(
            prepared.download.partial_path,
            format!(r"{UPDATE_ROOT}\0.3.0\{name}{PARTIAL_SUFFIX}")
        );
        assert_eq!(
            prepared.download.destination,
            format!(r"{UPDATE_ROOT}\0.3.0\{name}")
        );

        let complete = plan_update(
            &setup,
            &context(&policy, environment(1_000), &sums, &[], Some(1_000)),
        )
        .unwrap();
        assert_eq!(complete.download.resume_from, 1_000);
        assert_eq!(
            plan_update(
                &setup,
                &context(&policy, environment(1_000), &sums, &[], Some(1_001))
            ),
            Err(InstallError::SizeMismatch)
        );

        let zip_sums = checksums("NovaPlayer-0.3.0.zip", DIGEST);
        let zip = plan(AssetKind::PortableZip, "NovaPlayer-0.3.0.zip", "0.3.0");
        assert_eq!(
            plan_update(
                &zip,
                &context(&policy, environment(2_999), &zip_sums, &[], None)
            ),
            Err(InstallError::InsufficientDiskSpace { required: 3_000 })
        );
    }

    #[test]
    fn policy_blocks_skipped_prerelease_channel_and_unsupported_host() {
        let sums = checksums("NovaPlayer-0.3.0.zip", DIGEST);
        let zip = plan(AssetKind::PortableZip, "NovaPlayer-0.3.0.zip", "0.3.0");

        let mut skipped = confirmed();
        skipped.ignored_versions.push("v0.3.0".to_owned());
        assert_eq!(
            plan_update(
                &zip,
                &context(&skipped, environment(3_000), &sums, &[], None)
            ),
            Err(InstallError::SkippedVersion)
        );

        let mut prerelease = plan(
            AssetKind::PortableZip,
            "NovaPlayer-0.4.0-rc.1.zip",
            "0.4.0-rc.1",
        );
        prerelease.checksums_url = Some(format!("{HOST}/v0.4.0-rc.1/SHA256SUMS.txt"));
        let rc_sums = checksums("NovaPlayer-0.4.0-rc.1.zip", DIGEST);
        assert_eq!(
            plan_update(
                &prerelease,
                &context(&confirmed(), environment(3_000), &rc_sums, &[], None)
            ),
            Err(InstallError::ChannelBlocked)
        );
        let mut rc_policy = confirmed();
        rc_policy.channel = ReleasePreference::Newest;
        assert!(plan_update(
            &prerelease,
            &context(&rc_policy, environment(3_000), &rc_sums, &[], None)
        )
        .is_ok());

        let mut host = environment(3_000);
        host.os = Os::Linux;
        assert_eq!(
            plan_update(&zip, &context(&confirmed(), host, &sums, &[], None)),
            Err(InstallError::UnsupportedOs)
        );
        let mut old = environment(3_000);
        old.os_major = 9;
        assert_eq!(
            plan_update(&zip, &context(&confirmed(), old, &sums, &[], None)),
            Err(InstallError::UnsupportedOs)
        );
        let mut arm = environment(3_000);
        arm.arch = Arch::Aarch64;
        assert_eq!(
            plan_update(&zip, &context(&confirmed(), arm, &sums, &[], None)),
            Err(InstallError::UnsupportedArch)
        );
        assert_eq!(
            plan_update(
                &zip,
                &context(
                    &InstallPolicy::default(),
                    environment(3_000),
                    &sums,
                    &[],
                    None
                )
            ),
            Err(InstallError::ConfirmationRequired)
        );
        let mut none = zip.clone();
        none.update_available = false;
        assert_eq!(
            plan_update(
                &none,
                &context(&confirmed(), environment(3_000), &sums, &[], None)
            ),
            Err(InstallError::NoUpdate)
        );
    }

    #[test]
    fn progress_percent_and_eta_use_injected_time() {
        let progress = Progress {
            received: 250,
            total: 1_000,
            started_ms: 5_000,
            now_ms: 6_000,
        };
        assert_eq!(progress.percent(), 25);
        assert_eq!(progress.remaining(), 750);
        assert_eq!(progress.eta_ms(), Some(3_000));
        let unknown = Progress {
            started_ms: 5_000,
            now_ms: 5_000,
            ..progress
        };
        assert_eq!(unknown.eta_ms(), None);
        let done = Progress {
            received: 1_000,
            ..progress
        };
        assert_eq!(done.percent(), 100);
        assert_eq!(done.eta_ms(), Some(0));
        let over = Progress {
            received: 2_000,
            ..progress
        };
        assert_eq!(over.percent(), 100);
        assert_eq!(over.remaining(), 0);
    }

    #[test]
    fn cancel_stops_before_fetch_and_retries_only_transient_errors() {
        let mut control = DownloadControl::default();
        control.cancel();
        let request = FetchRequest {
            url: format!("{HOST}/v0.3.0/a.zip"),
            resume_from: 0,
            expected_len: 10,
        };
        let transport = FakeTransport::fail_times(0);
        assert_eq!(
            fetch_bytes(&transport, &request, &mut control, &RetryPolicy::default()),
            Err(FetchError::Canceled)
        );
        assert_eq!(transport.calls.get(), 0);

        let mut control = DownloadControl::default();
        let transport = FakeTransport::fail_times(2);
        let body =
            fetch_bytes(&transport, &request, &mut control, &RetryPolicy::default()).unwrap();
        assert_eq!(body.len(), 10);
        assert_eq!(transport.calls.get(), 3);
        assert_eq!(control.attempts(), 3);

        let policy = RetryPolicy::default();
        let control = DownloadControl::default();
        assert_eq!(
            retry_after(&InstallError::Transport, &control, &policy),
            RetryDecision::Retry {
                attempt: 1,
                delay_ms: 100
            }
        );
        assert_eq!(
            retry_after(&InstallError::ChecksumMismatch, &control, &policy),
            RetryDecision::Stop
        );
        let mut exhausted = control.clone();
        exhausted.begin_attempt();
        exhausted.begin_attempt();
        exhausted.begin_attempt();
        assert_eq!(
            retry_after(&InstallError::Transport, &exhausted, &policy),
            RetryDecision::Stop
        );
        let transport = FakeTransport::fail_times(99);
        assert_eq!(
            fetch_bytes(
                &transport,
                &request,
                &mut DownloadControl::default(),
                &policy
            ),
            Err(FetchError::Failed(InstallError::Transport))
        );
        assert_eq!(transport.calls.get(), 3);
    }

    #[test]
    fn http_failures_retry_only_when_transient() {
        let mut transport = FakeTransport::fail_times(0);
        transport.status = 404;
        let request = FetchRequest {
            url: String::new(),
            resume_from: 0,
            expected_len: 4,
        };
        assert_eq!(
            fetch_bytes(
                &transport,
                &request,
                &mut DownloadControl::default(),
                &RetryPolicy::default()
            ),
            Err(FetchError::Failed(InstallError::HttpStatus { status: 404 }))
        );
        assert_eq!(transport.calls.get(), 1);
        assert_eq!(
            failure_action(&InstallError::HttpStatus { status: 503 }),
            FailureAction::Retry
        );
    }

    #[test]
    fn installer_args_are_silent_and_restart_free() {
        let sums = checksums("NovaPlayer-Setup-0.3.0.exe", DIGEST);
        let prepared = plan_update(
            &plan(AssetKind::SetupExe, "NovaPlayer-Setup-0.3.0.exe", "0.3.0"),
            &context(&confirmed(), environment(1_000), &sums, &[], None),
        )
        .unwrap();
        match prepared.install.kind {
            InstallKind::Setup {
                executable,
                args,
                command_line: line,
            } => {
                assert_eq!(executable, prepared.download.destination);
                assert_eq!(args, ["/SILENT", "/NORESTART", "/NOCANCEL"]);
                assert_eq!(
                    line,
                    format!("\"{executable}\" /SILENT /NORESTART /NOCANCEL")
                );
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(prepared.install.launch, None);
        let mut with_launch = confirmed();
        with_launch.launch_after_install = true;
        let launched = plan_update(
            &plan(AssetKind::SetupExe, "NovaPlayer-Setup-0.3.0.exe", "0.3.0"),
            &context(&with_launch, environment(1_000), &sums, &[], None),
        )
        .unwrap();
        assert_eq!(
            launched.install.launch.unwrap().executable,
            format!(r"{SETUP_DIR}\{PORTABLE_EXE}")
        );
        assert!(launched.install.rollback.contains("unins000.exe"));
    }

    #[test]
    fn portable_extraction_stays_inside_the_root() {
        let sums = checksums("NovaPlayer-0.3.0.zip", DIGEST);
        let entries = vec![
            "nova-player.exe".to_owned(),
            "tools/ffmpeg.exe".to_owned(),
            "assets/".to_owned(),
        ];
        let root = r"%LOCALAPPDATA%\nova-player\updates\0.3.0\extracted";
        let planned = plan_extraction(root, &entries).unwrap();
        assert_eq!(planned[0].destination, format!("{root}\\nova-player.exe"));
        assert_eq!(planned[1].destination, format!("{root}\\tools\\ffmpeg.exe"));
        assert!(planned[2].is_dir);
        for bad in [
            "../evil.exe",
            "/evil.exe",
            r"C:\evil.exe",
            r"tools\..\..\evil.exe",
            "a/./evil.exe",
            "a//evil.exe",
            "a/evil.exe:stream",
            "a/\u{1}evil.exe",
        ] {
            assert_eq!(
                plan_extraction(root, &[bad.to_owned()]),
                Err(InstallError::UnsafeArchiveEntry),
                "must reject {bad:?}"
            );
        }
        let prepared = plan_update(
            &plan(AssetKind::PortableZip, "NovaPlayer-0.3.0.zip", "0.3.0"),
            &context(&confirmed(), environment(3_000), &sums, &entries, None),
        )
        .unwrap();
        match prepared.install.kind {
            InstallKind::Portable {
                extraction_root, ..
            } => assert_eq!(extraction_root, root),
            other => panic!("unexpected {other:?}"),
        }
        assert!(prepared.install.rollback.contains("portable folder"));
    }
}

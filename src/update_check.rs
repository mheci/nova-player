//! UI-free update-check model.
//!
//! Pure decision logic: parse SemVer, interpret a GitHub releases payload, pick
//! an asset for the target OS/arch, and return an *inspection plan*. It never
//! downloads, extracts, executes, reads credentials or sends telemetry. Network
//! access is injected through [`HttpGet`], so tests use fakes; the caller owns
//! the real transport and the eventual download.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::Deserialize;

/// Public releases endpoint. No token, no query string, no secret.
pub const RELEASES_URL: &str = "https://api.github.com/repos/mheci/nova-player/releases";
/// Minimum gap between automatic checks.
pub const CHECK_INTERVAL_SECS: u64 = 24 * 60 * 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateError {
    InvalidVersion,
    InvalidJson,
    InvalidUrl,
    ForeignHost,
    NoRelease,
    NoSuitableAsset,
    Http,
    CorruptChecksums,
    MissingChecksum,
}

impl fmt::Display for UpdateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::InvalidVersion => "version must be X.Y.Z or X.Y.Z-prerelease",
            Self::InvalidJson => "release response is not valid JSON",
            Self::InvalidUrl => "URL must be absolute https without userinfo",
            Self::ForeignHost => "URL host is not an allowed GitHub host",
            Self::NoRelease => "no eligible release was found",
            Self::NoSuitableAsset => "release has no asset for this OS/arch",
            Self::Http => "release request failed",
            Self::CorruptChecksums => "SHA256SUMS is malformed",
            Self::MissingChecksum => "SHA256SUMS has no entry for the asset",
        };
        f.write_str(text)
    }
}

impl std::error::Error for UpdateError {}

// ---------------------------------------------------------------- version

#[derive(Debug, Clone, PartialEq, Eq)]
enum Identifier {
    Num(u64),
    Alpha(String),
}

fn cmp_identifier(a: &Identifier, b: &Identifier) -> Ordering {
    match (a, b) {
        (Identifier::Num(x), Identifier::Num(y)) => x.cmp(y),
        (Identifier::Num(_), Identifier::Alpha(_)) => Ordering::Less,
        (Identifier::Alpha(_), Identifier::Num(_)) => Ordering::Greater,
        (Identifier::Alpha(x), Identifier::Alpha(y)) => x.cmp(y),
    }
}

/// Empty prerelease = stable, which sorts *after* any prerelease of the same
/// X.Y.Z. Otherwise SemVer's dot-by-dot identifier ordering applies.
fn cmp_pre(a: &[Identifier], b: &[Identifier]) -> Ordering {
    match (a.is_empty(), b.is_empty()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => {
            for (x, y) in a.iter().zip(b) {
                let order = cmp_identifier(x, y);
                if order != Ordering::Equal {
                    return order;
                }
            }
            a.len().cmp(&b.len())
        }
    }
}

/// `X.Y.Z` or `X.Y.Z-rc.N` (a leading `v` is accepted and ignored).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pre: Vec<Identifier>,
}

impl Version {
    pub fn parse(input: &str) -> Result<Self, UpdateError> {
        let text = input.trim();
        let text = text
            .strip_prefix('v')
            .or_else(|| text.strip_prefix('V'))
            .unwrap_or(text);
        let (core, pre) = match text.split_once('-') {
            Some((core, pre)) => (core, pre),
            None => (text, ""),
        };
        // Build metadata is deliberately not modeled: it has no precedence.
        if core.contains('+') || pre.contains('+') {
            return Err(UpdateError::InvalidVersion);
        }
        let mut parts = core.split('.');
        let major = parse_number(parts.next())?;
        let minor = parse_number(parts.next())?;
        let patch = parse_number(parts.next())?;
        if parts.next().is_some() {
            return Err(UpdateError::InvalidVersion);
        }
        let pre = if pre.is_empty() {
            Vec::new()
        } else {
            pre.split('.')
                .map(parse_identifier)
                .collect::<Result<Vec<_>, _>>()?
        };
        Ok(Self {
            major,
            minor,
            patch,
            pre,
        })
    }

    /// Version injected from `Cargo.toml` at compile time.
    pub fn current() -> Self {
        Self::parse(env!("CARGO_PKG_VERSION")).expect("Cargo.toml version must be valid SemVer")
    }

    pub fn is_prerelease(&self) -> bool {
        !self.pre.is_empty()
    }

    /// Normalized comparison/ignore key (no leading `v`).
    pub fn canonical(&self) -> String {
        let mut out = format!("{}.{}.{}", self.major, self.minor, self.patch);
        if !self.pre.is_empty() {
            out.push('-');
            for (i, id) in self.pre.iter().enumerate() {
                if i > 0 {
                    out.push('.');
                }
                match id {
                    Identifier::Num(n) => out.push_str(&n.to_string()),
                    Identifier::Alpha(a) => out.push_str(a),
                }
            }
        }
        out
    }
}

fn parse_number(part: Option<&str>) -> Result<u64, UpdateError> {
    match part {
        Some(p) if !p.is_empty() && !(p.len() > 1 && p.starts_with('0')) => {
            p.parse().map_err(|_| UpdateError::InvalidVersion)
        }
        _ => Err(UpdateError::InvalidVersion),
    }
}

fn parse_identifier(id: &str) -> Result<Identifier, UpdateError> {
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return Err(UpdateError::InvalidVersion);
    }
    if id.bytes().all(|b| b.is_ascii_digit()) {
        parse_number(Some(id)).map(Identifier::Num)
    } else {
        Ok(Identifier::Alpha(id.to_owned()))
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        self.major
            .cmp(&other.major)
            .then_with(|| self.minor.cmp(&other.minor))
            .then_with(|| self.patch.cmp(&other.patch))
            .then_with(|| cmp_pre(&self.pre, &other.pre))
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl FromStr for Version {
    type Err = UpdateError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical())
    }
}

// ------------------------------------------------------- GitHub payload

#[derive(Debug, Clone, Deserialize)]
pub struct GithubRelease {
    #[serde(default)]
    pub tag_name: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub prerelease: bool,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub html_url: String,
    #[serde(default)]
    pub assets: Vec<GithubAsset>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GithubAsset {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub browser_download_url: String,
}

/// Accepts both the single-object `/releases/latest` shape and the array
/// `/releases` shape. Drafts are dropped before any decision is made.
pub fn parse_releases(body: &[u8]) -> Result<Vec<GithubRelease>, UpdateError> {
    if let Ok(mut list) = serde_json::from_slice::<Vec<GithubRelease>>(body) {
        list.retain(|r| !r.draft);
        return Ok(list);
    }
    let one: GithubRelease = serde_json::from_slice(body).map_err(|_| UpdateError::InvalidJson)?;
    Ok(if one.draft { Vec::new() } else { vec![one] })
}

// ------------------------------------------------------------ asset match

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Windows,
    Linux,
    MacOS,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arch {
    X64,
    X86,
    Aarch64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target {
    pub os: Os,
    pub arch: Arch,
}

impl Target {
    /// The Windows build Nova publishes: untagged assets are this target.
    pub const WINDOWS_X64: Self = Self {
        os: Os::Windows,
        arch: Arch::X64,
    };
    /// The portable Wayland tarball.
    pub const LINUX_X64: Self = Self {
        os: Os::Linux,
        arch: Arch::X64,
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssetKind {
    SetupExe,
    PortableZip,
    /// `NovaPlayer-Linux-x86_64-<version>.tar.gz`
    PortableTarGz,
    Checksums,
}

fn classify_asset(name: &str) -> Option<AssetKind> {
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("sha256sums") {
        Some(AssetKind::Checksums)
    } else if lower.ends_with(".tar.gz") {
        Some(AssetKind::PortableTarGz)
    } else if lower.ends_with(".zip") {
        Some(AssetKind::PortableZip)
    } else if lower.ends_with(".exe") && lower.contains("setup") {
        Some(AssetKind::SetupExe)
    } else {
        None
    }
}

fn named_os(name: &str) -> Option<Os> {
    const TOKENS: &[(&str, Os)] = &[
        ("windows", Os::Windows),
        ("win32", Os::Windows),
        ("win64", Os::Windows),
        ("-win-", Os::Windows),
        ("-win_", Os::Windows),
        ("-win.", Os::Windows),
        ("linux", Os::Linux),
        ("macos", Os::MacOS),
        ("darwin", Os::MacOS),
        ("osx", Os::MacOS),
        ("apple", Os::MacOS),
    ];
    let lower = name.to_ascii_lowercase();
    TOKENS
        .iter()
        .find(|(token, _)| lower.contains(token))
        .map(|(_, os)| *os)
}

fn named_arch(name: &str) -> Option<Arch> {
    // Specific tokens first: "x86_64" must not be read as x86.
    const TOKENS: &[(&str, Arch)] = &[
        ("aarch64", Arch::Aarch64),
        ("arm64", Arch::Aarch64),
        ("x86_64", Arch::X64),
        ("amd64", Arch::X64),
        ("x64", Arch::X64),
        ("i686", Arch::X86),
        ("i386", Arch::X86),
        ("x86", Arch::X86),
    ];
    let lower = name.to_ascii_lowercase();
    TOKENS
        .iter()
        .find(|(token, _)| lower.contains(token))
        .map(|(_, arch)| *arch)
}

fn matches_target(name: &str, target: Target) -> bool {
    named_os(name).unwrap_or(Os::Windows) == target.os
        && named_arch(name).unwrap_or(Arch::X64) == target.arch
}

struct SelectedAssets<'a> {
    primary: &'a GithubAsset,
    checksums: Option<&'a GithubAsset>,
}

fn select_assets<'a>(release: &'a GithubRelease, target: Target) -> Option<SelectedAssets<'a>> {
    let mut primary: Option<&GithubAsset> = None;
    let mut checksums: Option<&GithubAsset> = None;
    for asset in &release.assets {
        match classify_asset(&asset.name) {
            Some(AssetKind::Checksums) => {
                if checksums.is_none() {
                    checksums = Some(asset);
                }
            }
            Some(
                kind @ (AssetKind::PortableZip | AssetKind::SetupExe | AssetKind::PortableTarGz),
            ) => {
                if !matches_target(&asset.name, target) {
                    continue;
                }
                // The portable archive is preferred: no installer executes.
                let upgrade = primary.is_none_or(|current: &GithubAsset| {
                    classify_asset(&current.name) == Some(AssetKind::SetupExe)
                        && kind == AssetKind::PortableZip
                });
                if upgrade {
                    primary = Some(asset);
                }
            }
            None => {}
        }
    }
    primary.map(|primary| SelectedAssets { primary, checksums })
}

// ------------------------------------------------------------ URL safety

struct UrlParts<'a> {
    host: &'a str,
}

fn url_parts(url: &str) -> Result<UrlParts<'_>, UpdateError> {
    let (scheme, rest) = url.split_once("://").ok_or(UpdateError::InvalidUrl)?;
    if !scheme.eq_ignore_ascii_case("https") {
        return Err(UpdateError::InvalidUrl);
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err(UpdateError::InvalidUrl);
    }
    let host = authority
        .rsplit_once(':')
        .map_or(authority, |(host, _)| host);
    if host.is_empty() {
        return Err(UpdateError::InvalidUrl);
    }
    Ok(UrlParts { host })
}

/// Only https on `github.com`, its asset CDN or `objects.githubusercontent.com`
/// is accepted for download and checksum URLs. Redirects are followed by the
/// transport, one validated hop at a time.
pub fn validate_download_url(url: &str) -> Result<(), UpdateError> {
    let parts = url_parts(url)?;
    if parts.host.eq_ignore_ascii_case("github.com")
        || parts
            .host
            .eq_ignore_ascii_case("objects.githubusercontent.com")
        || parts
            .host
            .eq_ignore_ascii_case("release-assets.githubusercontent.com")
    {
        Ok(())
    } else {
        Err(UpdateError::ForeignHost)
    }
}

pub fn validate_release_page(url: &str) -> Result<(), UpdateError> {
    if url_parts(url)?.host.eq_ignore_ascii_case("github.com") {
        Ok(())
    } else {
        Err(UpdateError::ForeignHost)
    }
}

// ---------------------------------------------------------------- policies

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReleasePreference {
    /// Ignore prereleases entirely (default).
    #[default]
    StableOnly,
    /// Prefer a stable release even if a higher prerelease exists.
    PreferStable,
    /// Highest version regardless of channel.
    Newest,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CheckPolicy {
    /// Wall-clock seconds supplied by the caller; never read internally.
    pub last_check_unix_secs: Option<u64>,
    /// Canonical versions the user chose to skip (with or without `v`).
    pub ignored_versions: Vec<String>,
    /// A manual check bypasses the 24 h throttle.
    pub user_initiated: bool,
}

impl CheckPolicy {
    pub fn should_check(&self, now_unix_secs: u64) -> bool {
        self.user_initiated
            || self
                .last_check_unix_secs
                .is_none_or(|last| now_unix_secs.saturating_sub(last) >= CHECK_INTERVAL_SECS)
    }

    pub fn ignore_version(&mut self, version: &Version) {
        let canonical = version.canonical();
        if !self
            .ignored_versions
            .iter()
            .any(|v| v.trim().trim_start_matches(['v', 'V']) == canonical)
        {
            self.ignored_versions.push(canonical);
        }
    }
}

fn is_ignored(version: &Version, ignored: &[String]) -> bool {
    let canonical = version.canonical();
    ignored
        .iter()
        .any(|v| v.trim().trim_start_matches(['v', 'V']) == canonical)
}

/// Newest eligible release. The rank puts stable above prerelease only for
/// [`ReleasePreference::PreferStable`]; [`ReleasePreference::StableOnly`] drops
/// prereleases first.
pub fn select_release<'a>(
    releases: &'a [GithubRelease],
    preference: ReleasePreference,
    ignored: &[String],
) -> Option<(&'a GithubRelease, Version)> {
    let mut best: Option<(&GithubRelease, Version, u8)> = None;
    for release in releases {
        if release.draft {
            continue;
        }
        let Ok(version) = Version::parse(&release.tag_name) else {
            continue;
        };
        let prerelease = version.is_prerelease();
        if preference == ReleasePreference::StableOnly && prerelease {
            continue;
        }
        if is_ignored(&version, ignored) {
            continue;
        }
        let rank = match preference {
            ReleasePreference::StableOnly => 0,
            ReleasePreference::PreferStable => u8::from(!prerelease),
            ReleasePreference::Newest => 1,
        };
        let better = best
            .as_ref()
            .is_none_or(|(_, current, current_rank)| (rank, &version) > (*current_rank, current));
        if better {
            best = Some((release, version, rank));
        }
    }
    best.map(|(release, version, _)| (release, version))
}

// -------------------------------------------------------------- checksums

/// Parse GNU-style `SHA256SUMS.txt`: `<64 hex>  <name>` (or ` *<name>`).
/// Blank lines are allowed; malformed, duplicate or unnamed entries are not.
pub fn parse_sha256sums(text: &str) -> Result<BTreeMap<String, String>, UpdateError> {
    let mut sums = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r').trim_start();
        if line.is_empty() {
            continue;
        }
        let mut fields = line.splitn(2, [' ', '\t']);
        let hash = fields.next().unwrap_or("");
        let name = fields
            .next()
            .unwrap_or("")
            .trim_start_matches([' ', '\t', '*']);
        if hash.len() != 64
            || !hash.bytes().all(|b| b.is_ascii_hexdigit())
            || name.is_empty()
            || name.contains(char::is_whitespace)
        {
            return Err(UpdateError::CorruptChecksums);
        }
        let name = name.to_ascii_lowercase();
        if sums.insert(name, hash.to_ascii_lowercase()).is_some() {
            return Err(UpdateError::CorruptChecksums);
        }
    }
    if sums.is_empty() {
        return Err(UpdateError::CorruptChecksums);
    }
    Ok(sums)
}

pub fn expected_digest<'a>(
    sums: &'a BTreeMap<String, String>,
    name: &str,
) -> Result<&'a str, UpdateError> {
    sums.get(&name.to_ascii_lowercase())
        .map(String::as_str)
        .ok_or(UpdateError::MissingChecksum)
}

/// Compare two lowercase-or-uppercase SHA256 hex strings without leaking a
/// mismatch position. The caller computes the actual digest of downloaded bytes.
pub fn digest_matches(expected: &str, actual: &str) -> bool {
    let valid = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
    if !valid(expected) || !valid(actual) {
        return false;
    }
    expected
        .bytes()
        .zip(actual.bytes())
        .fold(0u8, |acc, (a, b)| {
            acc | (a.to_ascii_lowercase() ^ b.to_ascii_lowercase())
        })
        == 0
}

// ------------------------------------------------------------------- check

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

/// Network boundary. Implementations may fail with any text; the model drops
/// it so a transport error cannot leak a URL or token into diagnostics.
pub trait HttpGet {
    fn get(&self, url: &str) -> Result<HttpResponse, String>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedAsset {
    pub name: String,
    pub url: String,
    pub size: u64,
    pub kind: AssetKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdatePlan {
    pub current: Version,
    pub latest: Version,
    pub update_available: bool,
    pub tag: String,
    pub release_page: String,
    /// The download to inspect; `None` when nothing newer is available.
    pub asset: Option<PlannedAsset>,
    pub checksums_url: Option<String>,
}

// A check yields at most one result and is not stored in bulk; boxing the plan
// would add an allocation for no benefit.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckResult {
    Throttled { next_allowed_unix_secs: u64 },
    Checked(UpdatePlan),
}

fn no_update_plan(current: &Version) -> UpdatePlan {
    UpdatePlan {
        current: current.clone(),
        latest: current.clone(),
        update_available: false,
        tag: String::new(),
        release_page: String::new(),
        asset: None,
        checksums_url: None,
    }
}

fn build_plan(
    release: &GithubRelease,
    latest: &Version,
    current: &Version,
    target: Target,
) -> Result<UpdatePlan, UpdateError> {
    let selected = select_assets(release, target).ok_or(UpdateError::NoSuitableAsset)?;
    let primary = selected.primary;
    validate_download_url(&primary.browser_download_url)?;
    let checksums_url = match selected.checksums {
        Some(asset) => {
            validate_download_url(&asset.browser_download_url)?;
            Some(asset.browser_download_url.clone())
        }
        None => None,
    };
    validate_release_page(&release.html_url)?;
    Ok(UpdatePlan {
        current: current.clone(),
        latest: latest.clone(),
        update_available: true,
        tag: release.tag_name.clone(),
        release_page: release.html_url.clone(),
        asset: Some(PlannedAsset {
            name: primary.name.clone(),
            url: primary.browser_download_url.clone(),
            size: primary.size,
            kind: classify_asset(&primary.name).ok_or(UpdateError::NoSuitableAsset)?,
        }),
        checksums_url,
    })
}

/// Fetch (through the injected transport) and decide. Nothing is downloaded
/// or run; the returned plan is the only artifact of a successful check.
pub fn check(
    http: &dyn HttpGet,
    policy: &CheckPolicy,
    now_unix_secs: u64,
    target: Target,
    preference: ReleasePreference,
) -> Result<CheckResult, UpdateError> {
    check_at(
        http,
        RELEASES_URL,
        &Version::current(),
        policy,
        now_unix_secs,
        target,
        preference,
    )
}

/// Like [`check`], but the caller supplies the endpoint and the version being
/// compared. Used by transports that choose `/releases/latest` for stable-only
/// checks or compare against a version other than this build's.
pub fn check_at(
    http: &dyn HttpGet,
    url: &str,
    current: &Version,
    policy: &CheckPolicy,
    now_unix_secs: u64,
    target: Target,
    preference: ReleasePreference,
) -> Result<CheckResult, UpdateError> {
    if !policy.should_check(now_unix_secs) {
        return Ok(CheckResult::Throttled {
            next_allowed_unix_secs: policy
                .last_check_unix_secs
                .unwrap_or(now_unix_secs)
                .saturating_add(CHECK_INTERVAL_SECS),
        });
    }
    let response = http.get(url).map_err(|_| UpdateError::Http)?;
    if !(200..300).contains(&response.status) {
        return Err(UpdateError::Http);
    }
    let releases = parse_releases(&response.body)?;
    let Some((release, latest)) = select_release(&releases, preference, &policy.ignored_versions)
    else {
        return Ok(CheckResult::Checked(no_update_plan(current)));
    };
    if latest <= *current {
        return Ok(CheckResult::Checked(no_update_plan(current)));
    }
    Ok(CheckResult::Checked(build_plan(
        release, &latest, current, target,
    )?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    struct FakeHttp {
        body: String,
        status: u16,
        calls: Cell<usize>,
    }

    impl FakeHttp {
        fn ok(body: &str) -> Self {
            Self {
                body: body.to_owned(),
                status: 200,
                calls: Cell::new(0),
            }
        }
    }

    impl HttpGet for FakeHttp {
        fn get(&self, url: &str) -> Result<HttpResponse, String> {
            assert_eq!(url, RELEASES_URL);
            self.calls.set(self.calls.get() + 1);
            Ok(HttpResponse {
                status: self.status,
                body: self.body.as_bytes().to_vec(),
            })
        }
    }

    fn asset(name: &str, size: u64, url: &str) -> String {
        format!(r#"{{"name":"{name}","size":{size},"browser_download_url":"{url}"}}"#)
    }

    fn release(tag: &str, prerelease: bool, assets: &str) -> String {
        format!(
            r#"{{"tag_name":"{tag}","name":"Nova {tag}","prerelease":{prerelease},"draft":false,"html_url":"https://github.com/mheci/nova-player/releases/tag/{tag}","assets":[{assets}]}}"#
        )
    }

    const HOST: &str = "https://github.com/mheci/nova-player/releases/download";

    fn real_assets() -> String {
        [
            asset(
                "SHA256SUMS.txt",
                100,
                &format!("{HOST}/v0.3.0/SHA256SUMS.txt"),
            ),
            asset(
                "NovaPlayer-Setup-0.3.0.exe",
                1000,
                &format!("{HOST}/v0.3.0/NovaPlayer-Setup-0.3.0.exe"),
            ),
            asset(
                "NovaPlayer-0.3.0.zip",
                900,
                "https://objects.githubusercontent.com/abc/NovaPlayer-0.3.0.zip",
            ),
        ]
        .join(",")
    }

    #[test]
    fn version_ordering_and_parsing() {
        let a = Version::parse("0.2.0").unwrap();
        let b = Version::parse("v0.2.1").unwrap();
        let c = Version::parse("0.3.0-rc.1").unwrap();
        let d = Version::parse("0.3.0-rc.2").unwrap();
        let e = Version::parse("0.3.0").unwrap();
        assert!(a < b && b < c && c < d && d < e);
        assert!(c.is_prerelease());
        assert!(!e.is_prerelease());
        assert_eq!(c.canonical(), "0.3.0-rc.1");
        assert_eq!(e.canonical(), "0.3.0");
        assert_eq!("v0.2.0".parse::<Version>().unwrap(), a);
        assert_eq!(
            Version::current(),
            Version::parse(env!("CARGO_PKG_VERSION")).unwrap()
        );
        for bad in [
            "",
            "1.2",
            "1.2.3.4",
            "1.2.x",
            "v",
            "1.2.3+meta",
            "0.2.0-rc.",
            "01.2.3",
        ] {
            assert!(Version::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn stable_and_prerelease_selection() {
        let list = format!(
            "[{},{}]",
            release("v0.3.0", false, ""),
            release("v0.4.0-rc.1", true, "")
        );
        let releases = parse_releases(list.as_bytes()).unwrap();
        assert_eq!(releases.len(), 2);
        for (preference, expected) in [
            (ReleasePreference::StableOnly, "0.3.0"),
            (ReleasePreference::PreferStable, "0.3.0"),
            (ReleasePreference::Newest, "0.4.0-rc.1"),
        ] {
            let (_, version) = select_release(&releases, preference, &[]).unwrap();
            assert_eq!(version.canonical(), expected);
        }
    }

    #[test]
    fn asset_selection_uses_os_arch_and_prefers_portable_zip() {
        let mut assets = real_assets();
        assets.push_str(&format!(
            ",{}",
            asset(
                "NovaPlayer-0.3.0-linux-x64.zip",
                800,
                &format!("{HOST}/v0.3.0/NovaPlayer-0.3.0-linux-x64.zip")
            )
        ));
        let releases = parse_releases(release("v0.3.0", false, &assets).as_bytes()).unwrap();
        let latest = Version::parse("0.3.0").unwrap();
        let current = Version::parse("0.2.0").unwrap();

        let plan = build_plan(&releases[0], &latest, &current, Target::WINDOWS_X64).unwrap();
        let chosen = plan.asset.unwrap();
        assert_eq!(chosen.name, "NovaPlayer-0.3.0.zip");
        assert_eq!(chosen.kind, AssetKind::PortableZip);
        assert_eq!(chosen.size, 900);
        assert!(plan.checksums_url.is_some());
        assert!(plan.update_available);

        let linux = Target {
            os: Os::Linux,
            arch: Arch::X64,
        };
        let plan = build_plan(&releases[0], &latest, &current, linux).unwrap();
        assert_eq!(plan.asset.unwrap().name, "NovaPlayer-0.3.0-linux-x64.zip");

        let mac = Target {
            os: Os::MacOS,
            arch: Arch::Aarch64,
        };
        assert_eq!(
            build_plan(&releases[0], &latest, &current, mac),
            Err(UpdateError::NoSuitableAsset)
        );
    }

    #[test]
    fn linux_tarball_and_setup_are_selected_per_target() {
        let assets = [
            asset(
                "NovaPlayer-Setup-0.5.0.exe",
                100,
                &format!("{HOST}/v0.5.0/NovaPlayer-Setup-0.5.0.exe"),
            ),
            asset(
                "NovaPlayer-Linux-x86_64-0.5.0.tar.gz",
                200,
                &format!("{HOST}/v0.5.0/NovaPlayer-Linux-x86_64-0.5.0.tar.gz"),
            ),
            asset(
                "SHA256SUMS.txt",
                10,
                &format!("{HOST}/v0.5.0/SHA256SUMS.txt"),
            ),
        ]
        .join(",");
        let releases = parse_releases(release("v0.5.0", false, &assets).as_bytes()).unwrap();
        let latest = Version::parse("0.5.0").unwrap();
        let current = Version::parse("0.4.0").unwrap();

        let windows = build_plan(&releases[0], &latest, &current, Target::WINDOWS_X64).unwrap();
        assert_eq!(windows.asset.as_ref().unwrap().kind, AssetKind::SetupExe);
        assert!(windows.checksums_url.is_some());

        let linux = build_plan(&releases[0], &latest, &current, Target::LINUX_X64).unwrap();
        let chosen = linux.asset.unwrap();
        assert_eq!(chosen.name, "NovaPlayer-Linux-x86_64-0.5.0.tar.gz");
        assert_eq!(chosen.kind, AssetKind::PortableTarGz);
        assert!(linux.checksums_url.is_some());
    }

    #[test]
    fn ignored_versions_suppress_the_plan() {
        let mut policy = CheckPolicy {
            ignored_versions: vec!["v0.3.0".into()],
            ..CheckPolicy::default()
        };
        // Ignore entries are normalized with or without a leading v.
        assert!(is_ignored(
            &Version::parse("0.3.0").unwrap(),
            &policy.ignored_versions
        ));
        let mut empty = CheckPolicy::default();
        empty.ignore_version(&Version::parse("v0.3.0").unwrap());
        assert_eq!(empty.ignored_versions, vec!["0.3.0".to_owned()]);
        empty.ignore_version(&Version::parse("0.3.0").unwrap());
        assert_eq!(empty.ignored_versions.len(), 1);
        policy.ignored_versions.clone_from(&empty.ignored_versions);

        // A newer release exists in the payload but is ignored, so no plan.
        let body = release("v0.3.0", false, &real_assets());
        let http = FakeHttp::ok(&body);
        match check(
            &http,
            &policy,
            1_000_000,
            Target::WINDOWS_X64,
            ReleasePreference::StableOnly,
        )
        .unwrap()
        {
            CheckResult::Checked(plan) => {
                assert!(!plan.update_available);
                assert!(plan.asset.is_none());
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(http.calls.get(), 1);
    }

    #[test]
    fn throttle_bypasses_for_manual_checks() {
        let body = release("v0.3.0", false, &real_assets());
        let http = FakeHttp::ok(&body);
        let now = 1_000_000u64;
        let recent = CheckPolicy {
            last_check_unix_secs: Some(now - 3600),
            ..CheckPolicy::default()
        };
        assert_eq!(
            check(
                &http,
                &recent,
                now,
                Target::WINDOWS_X64,
                ReleasePreference::StableOnly
            )
            .unwrap(),
            CheckResult::Throttled {
                next_allowed_unix_secs: now - 3600 + CHECK_INTERVAL_SECS
            }
        );
        assert_eq!(http.calls.get(), 0);

        let manual = CheckPolicy {
            user_initiated: true,
            ..recent
        };
        assert!(matches!(
            check(
                &http,
                &manual,
                now,
                Target::WINDOWS_X64,
                ReleasePreference::StableOnly
            ),
            Ok(CheckResult::Checked(_))
        ));
        let aged = CheckPolicy {
            last_check_unix_secs: Some(now - 25 * 3600),
            ..CheckPolicy::default()
        };
        assert!(matches!(
            check(
                &http,
                &aged,
                now,
                Target::WINDOWS_X64,
                ReleasePreference::StableOnly
            ),
            Ok(CheckResult::Checked(_))
        ));
        assert_eq!(http.calls.get(), 2);
    }

    #[test]
    fn malformed_json_and_http_failures() {
        for body in ["{ not json", "null", r#"{"tag_name":123}"#] {
            let http = FakeHttp::ok(body);
            assert_eq!(
                check(
                    &http,
                    &CheckPolicy::default(),
                    1,
                    Target::WINDOWS_X64,
                    ReleasePreference::StableOnly
                ),
                Err(UpdateError::InvalidJson)
            );
        }
        let http = FakeHttp {
            body: "{}".to_owned(),
            status: 503,
            calls: Cell::new(0),
        };
        assert_eq!(
            check(
                &http,
                &CheckPolicy::default(),
                1,
                Target::WINDOWS_X64,
                ReleasePreference::StableOnly
            ),
            Err(UpdateError::Http)
        );
    }

    #[test]
    fn foreign_and_insecure_urls_are_rejected() {
        for url in [
            "http://github.com/a",
            "https://evil.example/a",
            "https://github.com.evil.example/a",
            "https://user:pass@github.com/a",
            "https://",
            "github.com/a",
        ] {
            assert!(validate_download_url(url).is_err(), "{url}");
        }
        validate_download_url("https://github.com/mheci/nova-player/a").unwrap();
        validate_download_url("https://objects.githubusercontent.com/a").unwrap();
        validate_download_url("https://release-assets.githubusercontent.com/a").unwrap();
        assert!(validate_release_page("https://objects.githubusercontent.com/a").is_err());

        // A foreign asset URL cannot enter the plan even when JSON is valid.
        let assets = [
            asset(
                "SHA256SUMS.txt",
                10,
                &format!("{HOST}/v0.3.0/SHA256SUMS.txt"),
            ),
            asset(
                "NovaPlayer-0.3.0.zip",
                20,
                "https://evil.example/NovaPlayer-0.3.0.zip",
            ),
        ]
        .join(",");
        let releases = parse_releases(release("v0.3.0", false, &assets).as_bytes()).unwrap();
        assert_eq!(
            build_plan(
                &releases[0],
                &Version::parse("0.3.0").unwrap(),
                &Version::parse("0.2.0").unwrap(),
                Target::WINDOWS_X64,
            ),
            Err(UpdateError::ForeignHost)
        );
    }

    #[test]
    fn corrupt_checksums_are_rejected() {
        let h = "a".repeat(64);
        let h2 = "b".repeat(64);
        let good = format!("{h}  NovaPlayer-0.3.0.zip\n{h2} *SHA256SUMS.txt\n");
        let sums = parse_sha256sums(&good).unwrap();
        assert_eq!(expected_digest(&sums, "NovaPlayer-0.3.0.zip").unwrap(), h);
        assert!(digest_matches(&h, &h.to_ascii_uppercase()));
        assert!(!digest_matches(&h, &h2));
        assert!(!digest_matches("abc", "abc"));
        assert_eq!(
            expected_digest(&sums, "missing.zip"),
            Err(UpdateError::MissingChecksum)
        );
        for bad in [
            String::new(),
            "deadbeef  a.zip\n".to_owned(),
            format!("{}  a.zip\n", "z".repeat(64)),
            format!("{h}  \n"),
            format!("{h}  a.zip\n{h2}  a.zip\n"),
        ] {
            assert_eq!(
                parse_sha256sums(&bad),
                Err(UpdateError::CorruptChecksums),
                "{bad}"
            );
        }
    }
}

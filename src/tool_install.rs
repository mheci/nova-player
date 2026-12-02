//! Verified backend-tool updates for Windows.
//!
//! Planning and installing are separate from the network and the UI: the host
//! fetches a release document, [`plan_github`] or [`plan_ffmpeg`] validates the
//! asset, [`verify`] checks the published SHA256, and [`install`] replaces the
//! tool files. Nothing here launches a process, opens a window or trusts a
//! redirect.
//!
//! Only tools with a single self-contained asset are installed: yt-dlp, rqbit
//! and FFmpeg (essentials ZIP). mpv ships as a 7z archive with DLLs, so Nova
//! links to its release page instead of unpacking it here.

use std::fmt;
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::health_check::Tool;

/// GitHub release documents are small; the asset bytes are bounded separately.
pub const MAX_RELEASE_BYTES: u64 = 512 * 1024;
pub const MAX_ASSET_BYTES: u64 = 320 * 1024 * 1024;
/// FFmpeg essentials ZIP plus room for extraction.
pub const FFMPEG_ZIP_URL: &str = "https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip";
pub const FFMPEG_SHA_URL: &str =
    "https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip.sha256";
pub const FFMPEG_VERSION_URL: &str = "https://www.gyan.dev/ffmpeg/builds/release-version";
pub const YTDLP_RELEASES: &str = "https://api.github.com/repos/yt-dlp/yt-dlp/releases/latest";
pub const RQBIT_RELEASES: &str = "https://api.github.com/repos/ikatson/rqbit/releases/latest";
/// Extracted members Nova needs; ffplay is optional.
const FFMPEG_MEMBERS: &[&str] = &["ffmpeg.exe", "ffprobe.exe", "ffplay.exe"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolAssetKind {
    Exe,
    Zip,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolDownload {
    pub tool: Tool,
    pub version: String,
    pub url: String,
    pub file_name: String,
    pub kind: ToolAssetKind,
    /// Lowercase hex digest published by the vendor or GitHub.
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolInstallError {
    /// The tool has no single-asset installer (mpv).
    Unsupported,
    /// The release does not publish a verified asset for this tool.
    NoVerifiedAsset,
    /// The asset is not from an allowlisted host or does not match the plan.
    InvalidUrl,
    Http,
    TooLarge,
    ChecksumMismatch,
    /// The archive does not contain the expected executables.
    MissingExecutable,
    /// Nova's tools folder exists but cannot be written.
    ReadOnly,
    Io(String),
}

impl fmt::Display for ToolInstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => f.write_str("this tool has no verified single-asset update"),
            Self::NoVerifiedAsset => {
                f.write_str("the release has no asset with a published SHA256")
            }
            Self::InvalidUrl => f.write_str("the tool download URL is not allowed"),
            Self::Http => f.write_str("the tool download request failed"),
            Self::TooLarge => f.write_str("the tool download is larger than Nova accepts"),
            Self::ChecksumMismatch => f.write_str("the tool download did not match its SHA256"),
            Self::MissingExecutable => {
                f.write_str("the archive does not contain the expected executables")
            }
            Self::ReadOnly => f.write_str("Nova's tools folder is read-only"),
            Self::Io(message) => write!(f, "tool file operation failed: {message}"),
        }
    }
}

impl std::error::Error for ToolInstallError {}

impl From<std::io::Error> for ToolInstallError {
    fn from(error: std::io::Error) -> Self {
        if error.kind() == std::io::ErrorKind::PermissionDenied {
            Self::ReadOnly
        } else {
            Self::Io(error.to_string())
        }
    }
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    assets: Vec<ReleaseAsset>,
}

#[derive(Deserialize)]
struct ReleaseAsset {
    name: String,
    size: u64,
    browser_download_url: String,
    #[serde(default)]
    digest: Option<String>,
}

fn allowed_url(url: &str) -> bool {
    const HOSTS: &[&str] = &[
        "https://github.com/",
        "https://www.gyan.dev/",
        "https://objects.githubusercontent.com/",
    ];
    HOSTS.iter().any(|prefix| url.starts_with(prefix))
}

/// Pick a tool's asset out of a GitHub `releases/latest` document. The digest
/// must be published (`sha256:<hex>`); an unverified binary is never planned.
pub fn plan_github(tool: Tool, body: &[u8]) -> Result<ToolDownload, ToolInstallError> {
    let file_name = match tool {
        Tool::YtDlp => "yt-dlp.exe",
        Tool::Rqbit => "rqbit.exe",
        Tool::Mpv => return Err(ToolInstallError::Unsupported),
        Tool::Ffmpeg | Tool::Ffprobe => return Err(ToolInstallError::Unsupported),
    };
    let release: Release =
        serde_json::from_slice(body).map_err(|_| ToolInstallError::NoVerifiedAsset)?;
    let asset = release
        .assets
        .iter()
        .find(|asset| asset.name == file_name)
        .ok_or(ToolInstallError::NoVerifiedAsset)?;
    if asset.size == 0 || asset.size > MAX_ASSET_BYTES {
        return Err(ToolInstallError::TooLarge);
    }
    if !allowed_url(&asset.browser_download_url) {
        return Err(ToolInstallError::InvalidUrl);
    }
    let sha256 = asset
        .digest
        .as_deref()
        .and_then(|digest| digest.strip_prefix("sha256:"))
        .filter(|hex| is_hex_sha256(hex))
        .ok_or(ToolInstallError::NoVerifiedAsset)?
        .to_ascii_lowercase();
    Ok(ToolDownload {
        tool,
        version: release
            .tag_name
            .trim()
            .trim_start_matches(['v', 'V'])
            .to_owned(),
        url: asset.browser_download_url.clone(),
        file_name: file_name.to_owned(),
        kind: ToolAssetKind::Exe,
        sha256,
    })
}

/// FFmpeg publishes the digest as a separate one-line file.
pub fn plan_ffmpeg(version: &str, sha_text: &str) -> Result<ToolDownload, ToolInstallError> {
    let sha256 = sha_text
        .split_whitespace()
        .next()
        .filter(|hex| is_hex_sha256(hex))
        .ok_or(ToolInstallError::NoVerifiedAsset)?
        .to_ascii_lowercase();
    let version = version.trim().trim_start_matches(['v', 'V']);
    if version.is_empty() || version.len() > 64 {
        return Err(ToolInstallError::NoVerifiedAsset);
    }
    Ok(ToolDownload {
        tool: Tool::Ffmpeg,
        version: version.to_owned(),
        url: FFMPEG_ZIP_URL.to_owned(),
        file_name: "ffmpeg-release-essentials.zip".to_owned(),
        kind: ToolAssetKind::Zip,
        sha256,
    })
}

fn is_hex_sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Injected network boundary. Implementations must allowlist hosts, follow at
/// most a few redirects to allowlisted hosts, and bound the body.
pub trait HttpGet {
    fn get(&self, url: &str, max_bytes: u64) -> Result<Vec<u8>, ToolInstallError>;
}

/// Download, verify and install one tool. Returns a short `label version` line.
pub fn update_tool(http: &dyn HttpGet, tool: Tool, dir: &Path) -> Result<String, ToolInstallError> {
    let download = match tool {
        Tool::YtDlp | Tool::Rqbit => {
            let url = if tool == Tool::YtDlp {
                YTDLP_RELEASES
            } else {
                RQBIT_RELEASES
            };
            let body = http.get(url, MAX_RELEASE_BYTES)?;
            plan_github(tool, &body)?
        }
        Tool::Ffmpeg => {
            let version = String::from_utf8_lossy(&http.get(FFMPEG_VERSION_URL, 4096)?)
                .trim()
                .to_owned();
            let sha = String::from_utf8_lossy(&http.get(FFMPEG_SHA_URL, 4096)?).into_owned();
            plan_ffmpeg(&version, &sha)?
        }
        Tool::Mpv | Tool::Ffprobe => return Err(ToolInstallError::Unsupported),
    };
    let bytes = http.get(&download.url, MAX_ASSET_BYTES)?;
    install(&download, &bytes, dir)?;
    Ok(format!("{} {}", tool_label(tool), download.version))
}

pub fn tool_label(tool: Tool) -> &'static str {
    match tool {
        Tool::Mpv => "mpv",
        Tool::Ffmpeg => "FFmpeg",
        Tool::Ffprobe => "ffprobe",
        Tool::YtDlp => "yt-dlp",
        Tool::Rqbit => "rqbit",
    }
}

/// Verify the complete download before any file is replaced.
pub fn verify(download: &ToolDownload, bytes: &[u8]) -> Result<(), ToolInstallError> {
    if bytes.len() as u64 > MAX_ASSET_BYTES {
        return Err(ToolInstallError::TooLarge);
    }
    let actual = crate::update_install::sha256_hex(bytes);
    if actual != download.sha256 {
        return Err(ToolInstallError::ChecksumMismatch);
    }
    Ok(())
}

/// Replace the tool in `dir`. The old file is kept as `<name>.old` until the
/// new one is in place, so a failed rename can restore it.
pub fn install(
    download: &ToolDownload,
    bytes: &[u8],
    dir: &Path,
) -> Result<Vec<PathBuf>, ToolInstallError> {
    verify(download, bytes)?;
    fs::create_dir_all(dir)?;
    match download.kind {
        ToolAssetKind::Exe => {
            let target = dir.join(&download.file_name);
            write_atomic(&target, bytes)?;
            Ok(vec![target])
        }
        ToolAssetKind::Zip => install_zip(bytes, dir),
    }
}

fn install_zip(bytes: &[u8], dir: &Path) -> Result<Vec<PathBuf>, ToolInstallError> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
        .map_err(|error| ToolInstallError::Io(error.to_string()))?;
    // Extract into a staging folder first: a bad archive must not leave a
    // half-replaced ffmpeg/ffprobe pair behind.
    let staging = dir.join(".nova-tool-staging");
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging)?;
    let result = (|| {
        for index in 0..archive.len() {
            let mut entry = archive
                .by_index(index)
                .map_err(|error| ToolInstallError::Io(error.to_string()))?;
            if entry.is_dir() {
                continue;
            }
            let name = entry
                .name()
                .map_err(|error| ToolInstallError::Io(error.to_string()))?
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or_default()
                .to_owned();
            if !FFMPEG_MEMBERS.contains(&name.as_str()) {
                continue;
            }
            if entry.size() > MAX_ASSET_BYTES {
                return Err(ToolInstallError::TooLarge);
            }
            let mut data = Vec::with_capacity(entry.size() as usize);
            entry
                .read_to_end(&mut data)
                .map_err(|error| ToolInstallError::Io(error.to_string()))?;
            fs::write(staging.join(&name), &data)?;
        }
        if !staging.join("ffmpeg.exe").is_file() || !staging.join("ffprobe.exe").is_file() {
            return Err(ToolInstallError::MissingExecutable);
        }
        let mut written = Vec::new();
        for name in FFMPEG_MEMBERS {
            let staged = staging.join(name);
            if staged.is_file() {
                let target = dir.join(name);
                write_atomic(&target, &fs::read(&staged)?)?;
                written.push(target);
            }
        }
        Ok(written)
    })();
    let _ = fs::remove_dir_all(&staging);
    result
}

fn write_atomic(target: &Path, bytes: &[u8]) -> Result<(), ToolInstallError> {
    let temp = target.with_extension("new");
    let backup = target.with_extension("old");
    fs::write(&temp, bytes)?;
    if target.exists() {
        let _ = fs::remove_file(&backup);
        fs::rename(target, &backup)?;
        if let Err(error) = fs::rename(&temp, target) {
            let _ = fs::rename(&backup, target);
            let _ = fs::remove_file(&temp);
            return Err(error.into());
        }
        let _ = fs::remove_file(&backup);
    } else {
        fs::rename(&temp, target)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag: &str, name: &str, digest: Option<&str>, size: u64) -> String {
        let digest = digest
            .map(|digest| format!(r#","digest":"{digest}""#))
            .unwrap_or_default();
        format!(
            r#"{{"tag_name":"{tag}","assets":[{{"name":"{name}","size":{size},"browser_download_url":"https://github.com/owner/repo/releases/download/{tag}/{name}"{digest}}}]}}"#
        )
    }

    #[test]
    fn github_assets_need_a_published_digest() {
        let body = release("v2026.11.23", "yt-dlp.exe", Some("sha256:abc"), 10);
        assert_eq!(
            plan_github(Tool::YtDlp, body.as_bytes()),
            Err(ToolInstallError::NoVerifiedAsset)
        );

        let digest = "a".repeat(64);
        let body = release(
            "v2026.11.23",
            "yt-dlp.exe",
            Some(&format!("sha256:{digest}")),
            10,
        );
        let plan = plan_github(Tool::YtDlp, body.as_bytes()).unwrap();
        assert_eq!(plan.version, "2026.11.23");
        assert_eq!(plan.file_name, "yt-dlp.exe");
        assert_eq!(plan.sha256, digest);
        assert_eq!(plan.kind, ToolAssetKind::Exe);
    }

    #[test]
    fn unsupported_tools_and_foreign_urls_are_rejected() {
        assert_eq!(
            plan_github(Tool::Mpv, b"{}"),
            Err(ToolInstallError::Unsupported)
        );
        let digest = "b".repeat(64);
        let body = format!(
            r#"{{"tag_name":"v1","assets":[{{"name":"rqbit.exe","size":10,"browser_download_url":"https://evil.example/rqbit.exe","digest":"sha256:{digest}"}}]}}"#
        );
        assert_eq!(
            plan_github(Tool::Rqbit, body.as_bytes()),
            Err(ToolInstallError::InvalidUrl)
        );
    }

    #[test]
    fn ffmpeg_digest_is_parsed_from_its_checksum_file() {
        let digest = "c".repeat(64);
        let plan =
            plan_ffmpeg(" 9.1 ", &format!("{digest}  ffmpeg-release-essentials.zip")).unwrap();
        assert_eq!(plan.tool, Tool::Ffmpeg);
        assert_eq!(plan.version, "9.1");
        assert_eq!(plan.kind, ToolAssetKind::Zip);
        assert_eq!(plan.sha256, digest);
        assert_eq!(
            plan_ffmpeg("9.1", "not-a-digest"),
            Err(ToolInstallError::NoVerifiedAsset)
        );
    }

    #[test]
    fn verify_rejects_bytes_that_do_not_match() {
        let digest = "d".repeat(64);
        let plan = ToolDownload {
            tool: Tool::YtDlp,
            version: "1".into(),
            url: "https://github.com/owner/repo/yt-dlp.exe".into(),
            file_name: "yt-dlp.exe".into(),
            kind: ToolAssetKind::Exe,
            sha256: digest,
        };
        assert_eq!(
            verify(&plan, b"wrong"),
            Err(ToolInstallError::ChecksumMismatch)
        );
    }

    #[test]
    fn exe_install_replaces_the_target_and_keeps_it_on_checksum_failure() {
        let dir = std::env::temp_dir().join(format!("nova-tool-install-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("rqbit.exe");
        fs::write(&target, b"old").unwrap();

        let digest = crate::update_install::sha256_hex(b"new");
        let plan = ToolDownload {
            tool: Tool::Rqbit,
            version: "1".into(),
            url: "https://github.com/owner/repo/rqbit.exe".into(),
            file_name: "rqbit.exe".into(),
            kind: ToolAssetKind::Exe,
            sha256: digest,
        };
        install(&plan, b"new", &dir).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert!(!dir.join("rqbit.old").exists());

        let bad = ToolDownload {
            sha256: "e".repeat(64),
            ..plan
        };
        assert_eq!(
            install(&bad, b"other", &dir),
            Err(ToolInstallError::ChecksumMismatch)
        );
        assert_eq!(fs::read(&target).unwrap(), b"new");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn zip_install_extracts_only_the_ffmpeg_members() {
        let dir = std::env::temp_dir().join(format!("nova-tool-zip-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut buffer = Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut buffer);
            let options = zip::write::SimpleFileOptions::default();
            for (name, bytes) in [
                ("ffmpeg-release/bin/ffmpeg.exe", &b"ff"[..]),
                ("ffmpeg-release/bin/ffprobe.exe", &b"fp"[..]),
                ("ffmpeg-release/README.txt", &b"readme"[..]),
            ] {
                use std::io::Write;
                writer.start_file(name, options).unwrap();
                writer.write_all(bytes).unwrap();
            }
            writer.finish().unwrap();
        }
        let bytes = buffer.into_inner();
        let digest = crate::update_install::sha256_hex(&bytes);
        let plan = ToolDownload {
            tool: Tool::Ffmpeg,
            version: "9.1".into(),
            url: FFMPEG_ZIP_URL.into(),
            file_name: "ffmpeg.zip".into(),
            kind: ToolAssetKind::Zip,
            sha256: digest,
        };
        let written = install(&plan, &bytes, &dir).unwrap();
        assert_eq!(written.len(), 2);
        assert_eq!(fs::read(dir.join("ffmpeg.exe")).unwrap(), b"ff");
        assert_eq!(fs::read(dir.join("ffprobe.exe")).unwrap(), b"fp");
        assert!(!dir.join("README.txt").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}

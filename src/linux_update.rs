//! Portable tarball self-update for Wayland builds.
//!
//! The Linux release ships `NovaPlayer-Linux-x86_64-<version>.tar.gz` with the
//! `nova-player` binary at its root. This module verifies the tarball against
//! the release's `SHA256SUMS`, stages the binary under the XDG data directory
//! and, when the running executable is user-writable, swaps it atomically.
//! Package-managed installs (`/usr/bin/nova-player`) are left to their package
//! manager and only report the staged path.
//!
//! No network, process or window access happens here; the host supplies bytes.

use std::fmt;
use std::fs;
use std::io::Cursor;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::update_check::UpdatePlan;

pub const MAX_ASSET_BYTES: u64 = 320 * 1024 * 1024;
pub const BINARY_NAME: &str = "nova-player";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxUpdate {
    pub version: String,
    pub url: String,
    pub sha256: String,
    pub size: u64,
    pub checksums_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinuxUpdateError {
    NoUpdate,
    NoAsset,
    NoChecksums,
    ChecksumMismatch,
    SizeMismatch,
    Archive,
    MissingBinary,
    Io(String),
}

impl fmt::Display for LinuxUpdateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoUpdate => f.write_str("there is no update to install"),
            Self::NoAsset => f.write_str("the release has no Linux tarball"),
            Self::NoChecksums => f.write_str("the release has no SHA256SUMS asset"),
            Self::ChecksumMismatch => f.write_str("the download did not match SHA256SUMS"),
            Self::SizeMismatch => f.write_str("the download size does not match the release"),
            Self::Archive => f.write_str("the update archive could not be read"),
            Self::MissingBinary => f.write_str("the update archive has no nova-player binary"),
            Self::Io(message) => write!(f, "update file operation failed: {message}"),
        }
    }
}

impl std::error::Error for LinuxUpdateError {}

fn io(error: std::io::Error) -> LinuxUpdateError {
    LinuxUpdateError::Io(error.to_string())
}

/// Validate the selected release asset and the digest published for it.
pub fn plan(plan: &UpdatePlan, checksums_text: &str) -> Result<LinuxUpdate, LinuxUpdateError> {
    if !plan.update_available {
        return Err(LinuxUpdateError::NoUpdate);
    }
    let asset = plan.asset.as_ref().ok_or(LinuxUpdateError::NoAsset)?;
    let checksums_url = plan
        .checksums_url
        .clone()
        .ok_or(LinuxUpdateError::NoChecksums)?;
    let sha256 = crate::update_install::verify_checksums(checksums_text, &asset.name)
        .map_err(|_| LinuxUpdateError::ChecksumMismatch)?;
    Ok(LinuxUpdate {
        version: plan.latest.canonical(),
        url: asset.url.clone(),
        sha256,
        size: asset.size,
        checksums_url,
    })
}

pub fn verify(update: &LinuxUpdate, bytes: &[u8]) -> Result<(), LinuxUpdateError> {
    if bytes.len() as u64 != update.size || bytes.len() as u64 > MAX_ASSET_BYTES {
        return Err(LinuxUpdateError::SizeMismatch);
    }
    if crate::update_install::sha256_hex(bytes) != update.sha256 {
        return Err(LinuxUpdateError::ChecksumMismatch);
    }
    Ok(())
}

/// Extract the binary into `<root>/<version>/nova-player` and return its path.
/// Only an exact root-level `nova-player` entry is written, so archive
/// traversal cannot escape the destination.
pub fn stage(update: &LinuxUpdate, bytes: &[u8], root: &Path) -> Result<PathBuf, LinuxUpdateError> {
    verify(update, bytes)?;
    let dir = root.join(&update.version);
    fs::create_dir_all(&dir).map_err(io)?;
    let decoder = flate2::read::GzDecoder::new(Cursor::new(bytes));
    let mut archive = tar::Archive::new(decoder);
    let mut staged = None;
    for entry in archive.entries().map_err(|_| LinuxUpdateError::Archive)? {
        let mut entry = entry.map_err(|_| LinuxUpdateError::Archive)?;
        let path = entry.path().map_err(|_| LinuxUpdateError::Archive)?;
        if path.as_ref() != Path::new(BINARY_NAME) {
            continue;
        }
        let target = dir.join(BINARY_NAME);
        entry
            .unpack(&target)
            .map_err(|_| LinuxUpdateError::Archive)?;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).map_err(io)?;
        staged = Some(target);
    }
    staged.ok_or(LinuxUpdateError::MissingBinary)
}

/// Replace the running binary when its folder is writable. Returns `Ok(false)`
/// for package-managed installs, where the package manager owns the file.
pub fn swap(current_exe: &Path, staged: &Path) -> Result<bool, LinuxUpdateError> {
    let Some(dir) = current_exe.parent() else {
        return Ok(false);
    };
    let probe = dir.join(".nova-write-probe");
    match fs::write(&probe, b"") {
        Ok(()) => {
            let _ = fs::remove_file(&probe);
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => return Ok(false),
        Err(error) => return Err(io(error)),
    }
    let next = current_exe.with_extension("new");
    fs::copy(staged, &next).map_err(io)?;
    fs::set_permissions(&next, fs::Permissions::from_mode(0o755)).map_err(io)?;
    fs::rename(&next, current_exe).map_err(io)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update_check::{AssetKind, PlannedAsset, Target, Version};

    fn plan_for(size: u64) -> UpdatePlan {
        let latest = Version::parse("0.5.0").unwrap();
        UpdatePlan {
            current: Version::parse("0.4.0").unwrap(),
            latest: latest.clone(),
            update_available: true,
            tag: "v0.5.0".into(),
            asset: Some(PlannedAsset {
                name: "NovaPlayer-Linux-x86_64-0.5.0.tar.gz".into(),
                url: "https://github.com/mheci/nova-player/releases/download/v0.5.0/NovaPlayer-Linux-x86_64-0.5.0.tar.gz".into(),
                size,
                kind: AssetKind::PortableTarGz,
            }),
            checksums_url: Some(
                "https://github.com/mheci/nova-player/releases/download/v0.5.0/SHA256SUMS.txt".into(),
            ),
            release_page: "https://github.com/mheci/nova-player/releases/tag/v0.5.0".into(),
        }
    }

    fn tarball(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (name, bytes) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, name, *bytes).unwrap();
        }
        builder.into_inner().unwrap()
    }

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn plan_and_stage_verify_the_published_digest() {
        let binary = b"#!/bin/sh\necho nova\n";
        let bytes = gzip(&tarball(&[(BINARY_NAME, binary)]));
        let sha = crate::update_install::sha256_hex(&bytes);
        let sums = format!("{sha}  NovaPlayer-Linux-x86_64-0.5.0.tar.gz\n");
        let update = plan(&plan_for(bytes.len() as u64), &sums).unwrap();
        assert_eq!(update.version, "0.5.0");

        let root = std::env::temp_dir().join(format!("nova-linux-update-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let staged = stage(&update, &bytes, &root).unwrap();
        assert_eq!(fs::read(&staged).unwrap(), binary);
        assert_eq!(
            fs::metadata(&staged).unwrap().permissions().mode() & 0o111,
            0o111
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn checksum_size_and_missing_binary_are_rejected() {
        let bytes = gzip(&tarball(&[(BINARY_NAME, b"nova")]));
        let sha = crate::update_install::sha256_hex(&bytes);
        let sums = format!("{sha}  NovaPlayer-Linux-x86_64-0.5.0.tar.gz\n");
        let update = plan(&plan_for(bytes.len() as u64), &sums).unwrap();

        let root =
            std::env::temp_dir().join(format!("nova-linux-update-bad-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mut tampered = bytes.clone();
        tampered[0] ^= 0xff;
        assert_eq!(
            stage(&update, &tampered, &root),
            Err(LinuxUpdateError::ChecksumMismatch)
        );
        assert_eq!(
            stage(&update, &bytes[..bytes.len() - 1], &root),
            Err(LinuxUpdateError::SizeMismatch)
        );

        let empty = gzip(&tarball(&[("README-linux.txt", b"no binary")]));
        let empty_sha = crate::update_install::sha256_hex(&empty);
        let empty_sums = format!("{empty_sha}  NovaPlayer-Linux-x86_64-0.5.0.tar.gz\n");
        let empty_update = plan(&plan_for(empty.len() as u64), &empty_sums).unwrap();
        assert_eq!(
            stage(&empty_update, &empty, &root),
            Err(LinuxUpdateError::MissingBinary)
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn swap_replaces_a_writable_binary() {
        let root = std::env::temp_dir().join(format!("nova-linux-swap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let current = root.join(BINARY_NAME);
        let staged = root.join("staged");
        fs::write(&current, b"old").unwrap();
        fs::write(&staged, b"new").unwrap();
        assert!(swap(&current, &staged).unwrap());
        assert_eq!(fs::read(&current).unwrap(), b"new");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn plan_requires_a_linux_asset_and_checksums() {
        let mut plan = plan_for(10);
        plan.asset = None;
        assert_eq!(plan_update(&plan), Err(LinuxUpdateError::NoAsset));
        let mut plan = plan_for(10);
        plan.checksums_url = None;
        assert_eq!(plan_update(&plan), Err(LinuxUpdateError::NoChecksums));
        assert_eq!(Target::LINUX_X64.os, crate::update_check::Os::Linux);
    }

    fn plan_update(plan: &UpdatePlan) -> Result<LinuxUpdate, LinuxUpdateError> {
        super::plan(plan, "")
    }
}

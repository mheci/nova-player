//! UI-free resolver for open requests from argv, single-instance handoffs,
//! Explorer drops and playlist/CUE files.
//!
//! Callers hand in already-separated strings (paths, URLs, `magnet:` links or
//! `nova://open?url=` targets); this module classifies them, expands playlists,
//! CUE albums and directories into bounded queue entries, dedupes them and
//! returns a plan. It never touches playback, GPUI, ffprobe or the network.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::cue_sheet;
use crate::desktop_core::{self, DesktopError, OpenRequest};
use crate::net_smb;
use crate::player::{self, path_key};
use crate::playlist_io;
use crate::playlist_pls;
use crate::probe::{self, ProbeErrorKind, SourceProtocol};

/// Hard cap on entries in one plan. Playlist readers enforce the same bound.
pub const MAX_PLAN_ENTRIES: usize = playlist_io::MAX_ENTRIES;
/// Hard cap on media files found by one directory scan.
pub const MAX_DIRECTORY_ENTRIES: usize = 2_000;
/// Hard cap on directory entries visited, including non-media entries.
const MAX_DIRECTORY_SCAN: usize = 10_000;
/// Hard cap on inputs in one request (matches `win32_message::MAX_DROP_FILES`).
pub const MAX_INPUTS: usize = 256;
const MAX_WARNINGS: usize = 64;

/// How one open request was classified. `Mixed` means a multi-input request
/// contained more than one kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    MediaFile,
    M3u,
    Pls,
    Cue,
    Directory,
    Magnet,
    NetworkUrl,
    NovaUri,
    Mixed,
}

/// One playable range. Plain media and playlist entries start at zero with no
/// duration; CUE tracks and PLS entries carry their declared timing.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenEntry {
    pub path: PathBuf,
    pub start: f64,
    pub duration: Option<f64>,
    /// Redacted label suitable for display; remote URLs never include userinfo.
    pub label: String,
}

/// The result of resolving a request. Nothing is played until a caller acts on
/// `entries`; `warnings` reports skipped items, truncation and magnets that
/// still need torrent resolution.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenPlan {
    pub entries: Vec<OpenEntry>,
    pub warnings: Vec<String>,
    pub source_kind: SourceKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenError {
    EmptyRequest,
    OversizedPayload,
    InvalidInput(String),
    DevicePath,
    Traversal,
    UnsupportedScheme(String),
    FtpsUnsupported,
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyRequest => f.write_str("empty open request"),
            Self::OversizedPayload => f.write_str("open request exceeds the size limit"),
            Self::InvalidInput(message) => f.write_str(message),
            Self::DevicePath => f.write_str("device paths are not allowed as media sources"),
            Self::Traversal => f.write_str("parent traversal is not allowed in media paths"),
            Self::UnsupportedScheme(scheme) => {
                write!(f, "unsupported URI scheme: {scheme}")
            }
            Self::FtpsUnsupported => f.write_str(
                "FTPS media URLs are unsupported: FFmpeg has no ftps protocol; use sftp:// or https://",
            ),
        }
    }
}

impl std::error::Error for OpenError {}

impl From<String> for OpenError {
    fn from(message: String) -> Self {
        Self::InvalidInput(message)
    }
}

impl From<DesktopError> for OpenError {
    fn from(error: DesktopError) -> Self {
        match error {
            DesktopError::UnsupportedScheme(scheme) => Self::UnsupportedScheme(scheme),
            DesktopError::EmptyRequest => Self::EmptyRequest,
            DesktopError::OversizedPayload => Self::OversizedPayload,
            other => Self::InvalidInput(other.to_string()),
        }
    }
}

/// Classify one request without expanding it. Local directories are detected
/// on disk; URIs are validated by the existing desktop/network parsers.
pub fn classify(input: &str) -> Result<SourceKind, OpenError> {
    let text = check_text(input)?;
    let path = Path::new(text);
    if net_smb::is_smb_path(path) {
        return Ok(SourceKind::NetworkUrl);
    }
    let protocol = probe::classify_source(path);
    if protocol != SourceProtocol::Local {
        return if protocol == SourceProtocol::Ftps {
            Err(OpenError::FtpsUnsupported)
        } else {
            Ok(SourceKind::NetworkUrl)
        };
    }
    if scheme_of(text).is_some() {
        return match desktop_core::parse_arg(text)? {
            OpenRequest::Magnet(_) => Ok(SourceKind::Magnet),
            OpenRequest::NovaUri(_) => Ok(SourceKind::NovaUri),
            OpenRequest::HttpUrl(_) => Ok(SourceKind::NetworkUrl),
            _ => Err(OpenError::InvalidInput(
                "expected a media URI, magnet or nova:// target".into(),
            )),
        };
    }
    if cue_sheet::is_cue(path) {
        Ok(SourceKind::Cue)
    } else if player::is_playlist(path) {
        Ok(SourceKind::M3u)
    } else if playlist_pls::is_pls(path) {
        Ok(SourceKind::Pls)
    } else if path.is_dir() || text.ends_with(['/', '\\']) {
        Ok(SourceKind::Directory)
    } else if player::is_media(path) {
        Ok(SourceKind::MediaFile)
    } else {
        Err(OpenError::InvalidInput(format!(
            "unsupported media type: {}",
            text
        )))
    }
}

/// Resolve a list of already-separated requests into one bounded plan.
///
/// Invalid inputs in a multi-input request are reported as warnings so one bad
/// drop does not discard the rest; when nothing resolves, the first error is
/// returned instead.
pub fn resolve<I, S>(inputs: I) -> Result<OpenPlan, OpenError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut inputs = inputs.into_iter();
    let mut plan = OpenPlan {
        entries: Vec::new(),
        warnings: Vec::new(),
        source_kind: SourceKind::Mixed,
    };
    let mut seen = HashSet::new();
    let mut kind: Option<SourceKind> = None;
    let mut first_error = None;
    let mut count = 0usize;
    for item in inputs.by_ref().take(MAX_INPUTS) {
        count += 1;
        let text = item
            .as_ref()
            .to_str()
            .ok_or_else(|| OpenError::InvalidInput("open request is not valid UTF-8".into()))?;
        match resolve_one(text, &mut plan, &mut seen) {
            Ok(found) => {
                kind = Some(match kind {
                    None | Some(SourceKind::Mixed) if found == SourceKind::Mixed => {
                        SourceKind::Mixed
                    }
                    None => found,
                    Some(previous) if previous == found => previous,
                    Some(_) => SourceKind::Mixed,
                });
            }
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error.clone());
                }
                warn(&mut plan, format!("skipped open request: {error}"));
            }
        }
    }
    if inputs.next().is_some() {
        warn(
            &mut plan,
            format!("too many open requests; only the first {MAX_INPUTS} were used"),
        );
    }
    if count == 0 {
        return Err(OpenError::EmptyRequest);
    }
    if plan.entries.is_empty() {
        if let Some(error) = first_error {
            return Err(error);
        }
    }
    plan.source_kind = kind.unwrap_or(SourceKind::Mixed);
    Ok(plan)
}

/// Resolve requests that a handoff envelope already classified. Unwrapping a
/// `nova://` target is left to the URI branch so its kind is preserved.
pub fn resolve_requests(requests: &[OpenRequest]) -> Result<OpenPlan, OpenError> {
    let inputs: Vec<String> = requests
        .iter()
        .flat_map(desktop_core::expand)
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    resolve(inputs)
}

fn resolve_one(
    text: &str,
    plan: &mut OpenPlan,
    seen: &mut HashSet<String>,
) -> Result<SourceKind, OpenError> {
    let kind = classify(text)?;
    match kind {
        SourceKind::MediaFile | SourceKind::NetworkUrl => {
            push_path(plan, seen, Path::new(text), 0.0, None, None)?;
        }
        SourceKind::M3u => {
            let path = Path::new(text);
            for location in playlist_io::import_m3u(path)? {
                push_media(plan, seen, &location, 0.0, None, None);
            }
        }
        SourceKind::Pls => {
            let path = Path::new(text);
            for entry in playlist_pls::parse_pls(path)? {
                let duration = (entry.duration >= 0).then_some(entry.duration as f64);
                let title = (!entry.title.is_empty()).then_some(entry.title);
                push_media(plan, seen, &entry.location, 0.0, duration, title);
            }
        }
        SourceKind::Cue => {
            let album = cue_sheet::parse_cue(Path::new(text))?;
            for track in album.queue_entries() {
                push_media(
                    plan,
                    seen,
                    &track.path,
                    track.start,
                    track.duration,
                    Some(track.label),
                );
            }
        }
        SourceKind::Directory => scan_directory(Path::new(text), plan, seen)?,
        SourceKind::Magnet => {
            push_entry(
                plan,
                seen,
                OpenEntry {
                    path: PathBuf::from(text),
                    start: 0.0,
                    duration: None,
                    label: "magnet link".into(),
                },
            );
            warn(
                plan,
                "magnet link needs torrent resolution before it can be played".into(),
            );
        }
        SourceKind::NovaUri => {
            let inner = desktop_core::expand(&desktop_core::parse_arg(text)?);
            let nested = resolve(inner)?;
            for message in nested.warnings {
                warn(plan, message);
            }
            for entry in nested.entries {
                push_entry(plan, seen, entry);
            }
        }
        SourceKind::Mixed => unreachable!("classify never returns Mixed"),
    }
    Ok(kind)
}

fn scan_directory(
    folder: &Path,
    plan: &mut OpenPlan,
    seen: &mut HashSet<String>,
) -> Result<(), OpenError> {
    let folder = resolve_path(folder)?;
    let mut files = Vec::new();
    for item in fs::read_dir(&folder)
        .map_err(|error| {
            OpenError::InvalidInput(format!(
                "{}: could not read folder: {error}",
                folder.display()
            ))
        })?
        .take(MAX_DIRECTORY_SCAN)
    {
        let path = item
            .map_err(|error| {
                OpenError::InvalidInput(format!(
                    "{}: could not read folder entry: {error}",
                    folder.display()
                ))
            })?
            .path();
        if path.is_file()
            && player::is_media(&path)
            && !player::is_playlist(&path)
            && !playlist_pls::is_pls(&path)
            && !cue_sheet::is_cue(&path)
        {
            files.push(path);
            if files.len() > MAX_DIRECTORY_ENTRIES {
                break;
            }
        }
    }
    files.sort_by(|left, right| {
        path_key(left)
            .cmp(&path_key(right))
            .then_with(|| left.cmp(right))
    });
    if files.len() > MAX_DIRECTORY_ENTRIES {
        files.truncate(MAX_DIRECTORY_ENTRIES);
        warn(
            plan,
            format!("directory scan truncated at {MAX_DIRECTORY_ENTRIES} files"),
        );
    }
    for file in files {
        push_media(plan, seen, &file, 0.0, None, None);
    }
    Ok(())
}

/// Entries found inside a playlist/directory are optional: one bad location
/// only produces a warning instead of discarding the rest of the expansion.
fn push_media(
    plan: &mut OpenPlan,
    seen: &mut HashSet<String>,
    path: &Path,
    start: f64,
    duration: Option<f64>,
    label: Option<String>,
) {
    if let Err(error) = push_path(plan, seen, path, start, duration, label) {
        warn(plan, format!("skipped {}: {error}", path.display()));
    }
}

fn push_path(
    plan: &mut OpenPlan,
    seen: &mut HashSet<String>,
    path: &Path,
    start: f64,
    duration: Option<f64>,
    label: Option<String>,
) -> Result<(), OpenError> {
    let resolved = resolve_path(path)?;
    let label = label.unwrap_or_else(|| probe::source_display(&resolved));
    push_entry(
        plan,
        seen,
        OpenEntry {
            path: resolved,
            start,
            duration,
            label,
        },
    );
    Ok(())
}

fn push_entry(plan: &mut OpenPlan, seen: &mut HashSet<String>, entry: OpenEntry) {
    if plan.entries.len() >= MAX_PLAN_ENTRIES {
        if !plan
            .warnings
            .iter()
            .any(|message| message.starts_with("open plan truncated"))
        {
            warn(
                plan,
                format!("open plan truncated at {MAX_PLAN_ENTRIES} entries"),
            );
        }
        return;
    }
    if seen.insert(entry_key(&entry)) {
        plan.entries.push(entry);
    }
}

/// Network URLs are deduped by their exact text; local and UNC paths by the
/// case-normalized path key plus the play start (CUE tracks share one file).
fn entry_key(entry: &OpenEntry) -> String {
    let protocol = probe::classify_source(&entry.path);
    if protocol.is_remote() && protocol != SourceProtocol::Unc {
        format!("u\0{}", entry.path.to_string_lossy())
    } else {
        let start = if entry.start == 0.0 {
            0u64
        } else {
            entry.start.to_bits()
        };
        format!("p\0{}\0{start:016x}", path_key(&entry.path))
    }
}

/// Validate one media location. Network URLs keep their exact spelling (only
/// WebDAV is rewritten by `probe`, and we deliberately ignore that rewrite);
/// UNC/SMB sources are normalized to a conventional UNC path.
fn resolve_path(path: &Path) -> Result<PathBuf, OpenError> {
    match probe::classify_source(path) {
        SourceProtocol::Ftps => Err(OpenError::FtpsUnsupported),
        SourceProtocol::Smb | SourceProtocol::Unc => {
            net_smb::normalize(path).map_err(|error| OpenError::InvalidInput(error.to_string()))
        }
        SourceProtocol::Local => {
            check_local(path)?;
            Ok(path.to_owned())
        }
        _ => {
            probe::normalize_source(path).map_err(|error| {
                if error.kind == ProbeErrorKind::Unsupported {
                    OpenError::FtpsUnsupported
                } else {
                    OpenError::InvalidInput(error.message)
                }
            })?;
            Ok(path.to_owned())
        }
    }
}

fn check_local(path: &Path) -> Result<(), OpenError> {
    let text = path.to_string_lossy();
    if text.is_empty() {
        return Err(OpenError::EmptyRequest);
    }
    if text.len() > desktop_core::MAX_REQUEST_BYTES {
        return Err(OpenError::OversizedPayload);
    }
    if text.chars().any(char::is_control) {
        return Err(OpenError::InvalidInput(
            "control character in media path".into(),
        ));
    }
    let lower = text.to_ascii_lowercase();
    if [
        r"\\?\",
        r"\\.\",
        r"\\??\",
        r"\??\",
        "//?/",
        "//./",
        "//??/",
        r"\device\",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
    {
        return Err(OpenError::DevicePath);
    }
    if path.components().any(|part| part == Component::ParentDir) {
        return Err(OpenError::Traversal);
    }
    Ok(())
}

fn check_text(input: &str) -> Result<&str, OpenError> {
    let text = input.trim();
    if text.is_empty() {
        return Err(OpenError::EmptyRequest);
    }
    if text.len() > desktop_core::MAX_REQUEST_BYTES {
        return Err(OpenError::OversizedPayload);
    }
    if text.chars().any(char::is_control) {
        return Err(OpenError::InvalidInput(
            "control character in open request".into(),
        ));
    }
    Ok(text)
}

/// Same shape as `desktop_core::scheme_of`: drive letters are not schemes.
fn scheme_of(text: &str) -> Option<&str> {
    let (scheme, _) = text.split_once(':')?;
    (scheme.len() >= 2
        && scheme.as_bytes()[0].is_ascii_alphabetic()
        && scheme
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.')))
    .then_some(scheme)
}

fn warn(plan: &mut OpenPlan, message: String) {
    if plan.warnings.len() < MAX_WARNINGS {
        plan.warnings.push(message);
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            loop {
                let id = NEXT.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir().join(format!(
                    "nova-media-open-{label}-{}-{id}",
                    std::process::id()
                ));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("create temp directory: {error}"),
                }
            }
        }

        fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, bytes).unwrap();
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn paths(plan: &OpenPlan) -> Vec<PathBuf> {
        plan.entries
            .iter()
            .map(|entry| entry.path.clone())
            .collect()
    }

    #[test]
    fn classifies_every_request_kind() {
        let temp = TempDir::new("kinds");
        let media = temp.write("movie.mkv", b"media");
        let m3u = temp.write("list.m3u8", b"#EXTM3U\nsub/a.mp4\n");
        let pls = temp.write("list.pls", b"[playlist]\nFile1=a.mp4\n");
        let cue = temp.write(
            "album.cue",
            b"FILE \"a.flac\" WAVE\nTRACK 01 AUDIO\nINDEX 01 00:00:00\n",
        );
        assert_eq!(
            classify(&media.to_string_lossy()),
            Ok(SourceKind::MediaFile)
        );
        assert_eq!(classify(&m3u.to_string_lossy()), Ok(SourceKind::M3u));
        assert_eq!(classify(&pls.to_string_lossy()), Ok(SourceKind::Pls));
        assert_eq!(classify(&cue.to_string_lossy()), Ok(SourceKind::Cue));
        assert_eq!(
            classify(&temp.0.to_string_lossy()),
            Ok(SourceKind::Directory)
        );
        assert_eq!(classify("magnet:?xt=urn:btih:abc"), Ok(SourceKind::Magnet));
        assert_eq!(
            classify("https://example.test/a.mp4?token=1"),
            Ok(SourceKind::NetworkUrl)
        );
        assert_eq!(
            classify(r"\\Server\Share\a.mkv"),
            Ok(SourceKind::NetworkUrl)
        );
        assert_eq!(
            classify("nova://open?url=https%3A%2F%2Fexample.test%2Fa.mp4"),
            Ok(SourceKind::NovaUri)
        );
    }

    #[test]
    fn media_and_relative_m3u_entries_resolve() {
        let temp = TempDir::new("m3u");
        let nested = temp.write("sub/a.mp4", b"media");
        let list = temp.write(
            "list.m3u8",
            format!(
                "#EXTM3U\nsub/a.mp4\nhttps://example.test/stream.mkv?sig=A%2Fb\n{}\n",
                nested.display()
            )
            .as_bytes(),
        );
        let file_plan =
            resolve([temp.write("b.mp4", b"media").to_string_lossy().into_owned()]).unwrap();
        assert_eq!(file_plan.source_kind, SourceKind::MediaFile);
        assert_eq!(file_plan.entries[0].start, 0.0);
        assert_eq!(file_plan.entries[0].duration, None);

        let plan = resolve([list.to_string_lossy().into_owned()]).unwrap();
        assert_eq!(plan.source_kind, SourceKind::M3u);
        assert_eq!(plan.warnings, Vec::<String>::new());
        assert_eq!(
            paths(&plan),
            vec![
                nested,
                PathBuf::from("https://example.test/stream.mkv?sig=A%2Fb"),
            ]
        );
    }

    #[test]
    fn pls_entries_keep_declared_durations_and_url_text() {
        let temp = TempDir::new("pls");
        let list = temp.write(
            "list.pls",
            b"[playlist]\nNumberOfEntries=2\nFile1=sub/a.mp3\nLength1=42\nFile2=https://EXAMPLE.test/x.mp3?k=V%2F1\nLength2=-1\n",
        );
        let plan = resolve([list.to_string_lossy().into_owned()]).unwrap();
        assert_eq!(plan.source_kind, SourceKind::Pls);
        assert_eq!(paths(&plan)[0], temp.0.join("sub/a.mp3"));
        assert_eq!(plan.entries[0].duration, Some(42.0));
        assert_eq!(
            plan.entries[1].path,
            PathBuf::from("https://EXAMPLE.test/x.mp3?k=V%2F1")
        );
        assert_eq!(plan.entries[1].duration, None);
    }

    #[test]
    fn cue_album_becomes_track_ranges() {
        let temp = TempDir::new("cue");
        let cue = temp.write(
            "album.cue",
            b"TITLE \"Album\"\r\nFILE \"disc.flac\" WAVE\r\n  TRACK 01 AUDIO\r\n    TITLE \"One\"\r\n    INDEX 01 00:00:00\r\n  TRACK 02 AUDIO\r\n    TITLE \"Two\"\r\n    INDEX 01 01:00:00\r\n",
        );
        let plan = resolve([cue.to_string_lossy().into_owned()]).unwrap();
        assert_eq!(plan.source_kind, SourceKind::Cue);
        assert_eq!(paths(&plan), vec![temp.0.join("disc.flac"); 2]);
        assert_eq!(plan.entries[0].start, 0.0);
        assert_eq!(plan.entries[0].duration, Some(60.0));
        assert_eq!(plan.entries[1].start, 60.0);
        assert_eq!(plan.entries[1].duration, None);
        assert_eq!(plan.entries[1].label, "02. Two");
    }

    #[test]
    fn directory_scan_is_sorted_and_bounded() {
        let temp = TempDir::new("dir");
        let folder = temp.0.join("media");
        fs::create_dir(&folder).unwrap();
        for index in 0..MAX_DIRECTORY_ENTRIES + 2 {
            fs::write(folder.join(format!("f{index:05}.mkv")), b"media").unwrap();
        }
        fs::write(folder.join("notes.txt"), b"text").unwrap();
        fs::write(folder.join("list.m3u"), b"#EXTM3U\n").unwrap();

        let plan = resolve([folder.to_string_lossy().into_owned()]).unwrap();
        assert_eq!(plan.source_kind, SourceKind::Directory);
        assert_eq!(plan.entries.len(), MAX_DIRECTORY_ENTRIES);
        assert!(plan.warnings.iter().any(|w| w.contains("truncated")));
        assert!(plan
            .entries
            .windows(2)
            .all(|pair| pair[0].path <= pair[1].path));
        assert!(!paths(&plan).iter().any(|path| path.extension().is_none()));
    }

    #[test]
    fn mixed_drops_are_deduped_and_urls_are_preserved() {
        let temp = TempDir::new("mixed");
        let movie = temp.write("movie.mkv", b"media");
        let list = temp.write(
            "list.m3u8",
            format!("#EXTM3U\n{}\nmovie.mkv\n", movie.display()).as_bytes(),
        );
        let url = "https://example.test/v.mp4?sig=AbC%2F";
        let plan = resolve([
            movie.to_string_lossy().into_owned(),
            url.to_owned(),
            url.to_owned(),
            list.to_string_lossy().into_owned(),
        ])
        .unwrap();
        assert_eq!(plan.source_kind, SourceKind::Mixed);
        assert_eq!(paths(&plan), vec![movie, PathBuf::from(url)]);
        assert_eq!(plan.entries[1].path, PathBuf::from(url));
    }

    #[test]
    fn magnet_and_nova_uri_are_preserved_or_unwrapped() {
        let magnet = "magnet:?xt=urn:btih:deadbeef";
        let plan = resolve([magnet]).unwrap();
        assert_eq!(plan.source_kind, SourceKind::Magnet);
        assert_eq!(plan.entries[0].path, PathBuf::from(magnet));
        assert!(plan.warnings.iter().any(|w| w.contains("torrent")));

        let plan = resolve(["nova://open?url=https%3A%2F%2Fexample.test%2Fn.mp4"]).unwrap();
        assert_eq!(plan.source_kind, SourceKind::NovaUri);
        assert_eq!(
            paths(&plan),
            vec![PathBuf::from("https://example.test/n.mp4")]
        );
        let nested = resolve(["nova://open?url=nova%3A%2F%2Fopen%3Furl%3Dx"]);
        assert!(nested.is_err());
    }

    #[test]
    fn unc_and_smb_sources_normalize_to_unc_paths() {
        let plan = resolve([
            r"\\Server\Share\Movies\film.mkv".to_owned(),
            "smb://Server/Share/Movies/other.mkv".to_owned(),
        ])
        .unwrap();
        assert_eq!(
            paths(&plan),
            vec![
                PathBuf::from(r"\\Server\Share\Movies\film.mkv"),
                PathBuf::from(r"\\Server\Share\Movies\other.mkv"),
            ]
        );
        let deduped = resolve([
            r"\\Server\Share\Movies\film.mkv".to_owned(),
            "smb://Server/Share/Movies/film.mkv".to_owned(),
        ])
        .unwrap();
        assert_eq!(paths(&deduped).len(), 1);
    }

    #[test]
    fn unsupported_device_traversal_and_ftps_requests_are_rejected() {
        for input in [
            r"\\?\C:\Media\film.mkv",
            r"\\.\C:\Media\film.mkv",
            "C:\\Media\\..\\secret.mp4",
            "file:///C:/Media/film.mkv",
            "javascript:alert(1)",
            "ftps://user:pass@host:990/film.mp4",
            "",
        ] {
            let error = resolve([input]).unwrap_err();
            let message = error.to_string();
            assert!(!message.is_empty(), "{input}");
            assert!(
                matches!(
                    error,
                    OpenError::DevicePath
                        | OpenError::Traversal
                        | OpenError::UnsupportedScheme(_)
                        | OpenError::FtpsUnsupported
                        | OpenError::EmptyRequest
                        | OpenError::InvalidInput(_)
                ),
                "{input}: {message}"
            );
        }
        assert_eq!(classify("ftps://host/f"), Err(OpenError::FtpsUnsupported));
        assert_eq!(resolve(Vec::<String>::new()), Err(OpenError::EmptyRequest));
    }

    #[test]
    fn bad_inputs_in_a_mixed_drop_become_warnings() {
        let temp = TempDir::new("bad-drop");
        let movie = temp.write("ok.mp4", b"media");
        let plan = resolve([
            movie.to_string_lossy().into_owned(),
            r"\\?\C:\bad.mp4".to_owned(),
            "notes.txt".to_owned(),
        ])
        .unwrap();
        assert_eq!(paths(&plan), vec![movie]);
        assert_eq!(plan.warnings.len(), 2);
        assert!(plan.warnings[0].contains("device paths"));
    }

    #[test]
    fn input_count_is_capped() {
        let inputs: Vec<String> = (0..MAX_INPUTS + 20)
            .map(|index| format!("C:\\Media\\f{index}.mp4"))
            .collect();
        let plan = resolve(inputs).unwrap();
        assert_eq!(plan.entries.len(), MAX_INPUTS);
        assert!(plan
            .warnings
            .iter()
            .any(|w| w.contains("too many open requests")));
    }

    #[test]
    fn handoff_requests_resolve_through_the_same_path() {
        let temp = TempDir::new("handoff");
        let movie = temp.write("movie.mp4", b"media");
        let requests = desktop_core::parse_argv([
            movie.to_string_lossy(),
            std::borrow::Cow::Borrowed("https://example.test/a.mp4"),
        ])
        .unwrap();
        let plan = resolve_requests(&requests).unwrap();
        assert_eq!(
            paths(&plan),
            vec![movie, PathBuf::from("https://example.test/a.mp4")]
        );
    }
}

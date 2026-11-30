//! UI-free model for browsing an SMB/UNC share.
//!
//! A [`SmbBrowser`] owns a normalized share root, the current directory, one
//! bounded listing, a cursor and back/forward history. Filesystem access goes
//! through [`DirectoryReader`] so the model can be exercised with temporary
//! directories and scripted failures. There is no UI, network discovery, or
//! playback here; callers act on [`Entry::path`] themselves.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{self, Metadata};
use std::io;
use std::path::{Path, PathBuf};

use crate::net_smb;

/// Default cap on entries kept in one directory listing.
pub const DEFAULT_MAX_ENTRIES: usize = 10_000;
/// Default cap on how far below the share root the browser may descend.
pub const DEFAULT_MAX_DEPTH: usize = 32;

/// Bounds for one browser instance. Exceeding a bound is an error, never a silent truncation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BrowseLimits {
    pub max_entries: usize,
    pub max_depth: usize,
}

impl Default for BrowseLimits {
    fn default() -> Self {
        Self {
            max_entries: DEFAULT_MAX_ENTRIES,
            max_depth: DEFAULT_MAX_DEPTH,
        }
    }
}

/// Safe, credential-free failure states. Display text is always static so a
/// reader's underlying error (which may quote paths or credentials) is never surfaced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserError {
    InvalidSource,
    NotFound,
    AccessDenied,
    Offline,
    Unavailable,
    Depth { max_depth: usize },
    Entries { max_entries: usize },
}

impl fmt::Display for BrowserError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSource => f.write_str("invalid SMB share path"),
            Self::NotFound => f.write_str("the network path was not found"),
            Self::AccessDenied => f.write_str("access to this location was denied"),
            Self::Offline => f.write_str("the network location is unavailable"),
            Self::Unavailable => f.write_str("this location cannot be browsed"),
            Self::Depth { max_depth } => write!(f, "maximum browse depth {max_depth} exceeded"),
            Self::Entries { max_entries } => {
                write!(f, "directory has more than {max_entries} entries")
            }
        }
    }
}

impl std::error::Error for BrowserError {}

/// Validate an SMB source through [`net_smb`] and return its normalized UNC path.
pub fn normalize_share(path: &Path) -> Result<PathBuf, BrowserError> {
    net_smb::normalize(path).map_err(|_| BrowserError::InvalidSource)
}

/// Build a share path from its parts and normalize it. Sub-paths are checked by
/// [`net_smb`], so `..` segments and invalid components are rejected.
pub fn build_share_path(
    server: &str,
    share: &str,
    subpath: &Path,
) -> Result<PathBuf, BrowserError> {
    let mut text = format!(r"\\{server}\{share}");
    if !subpath.as_os_str().is_empty() {
        text.push('\\');
        text.push_str(&subpath.to_string_lossy().replace('/', "\\"));
    }
    normalize_share(Path::new(&text))
}

/// How a reader saw a filesystem entry. `Link` and reparse points are never entered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawFileType {
    Directory,
    File,
    Link,
    Other,
}

/// One unfiltered entry produced by a [`DirectoryReader`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawEntry {
    pub name: OsString,
    pub file_type: RawFileType,
    pub hidden: bool,
    pub system: bool,
    pub reparse_point: bool,
}

/// Minimal filesystem seam: read one directory without following links.
pub trait DirectoryReader {
    fn read_dir(&self, path: &Path) -> io::Result<Vec<RawEntry>>;
}

/// [`DirectoryReader`] backed by `std::fs`. `symlink_metadata` plus the Windows
/// reparse attribute makes junctions and other reparse points identifiable.
#[derive(Debug, Default, Clone, Copy)]
pub struct FsDirectoryReader;

impl DirectoryReader for FsDirectoryReader {
    fn read_dir(&self, path: &Path) -> io::Result<Vec<RawEntry>> {
        let mut entries = Vec::new();
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let name = entry.file_name();
            let metadata = fs::symlink_metadata(entry.path())?;
            let file_type = metadata.file_type();
            let hidden = is_hidden(&name, &metadata);
            let system = is_system(&metadata);
            let reparse_point = is_reparse_point(&metadata);
            entries.push(RawEntry {
                name,
                file_type: if file_type.is_symlink() {
                    RawFileType::Link
                } else if file_type.is_dir() {
                    RawFileType::Directory
                } else if file_type.is_file() {
                    RawFileType::File
                } else {
                    RawFileType::Other
                },
                hidden,
                system,
                reparse_point,
            });
        }
        Ok(entries)
    }
}

#[cfg(windows)]
fn is_hidden(name: &OsStr, metadata: &Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;

    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
    name.to_str().is_some_and(|name| name.starts_with('.'))
        || metadata.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0
}

#[cfg(not(windows))]
fn is_hidden(name: &OsStr, _metadata: &Metadata) -> bool {
    name.to_str().is_some_and(|name| name.starts_with('.'))
}

#[cfg(windows)]
fn is_system(metadata: &Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;

    const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;
    metadata.file_attributes() & FILE_ATTRIBUTE_SYSTEM != 0
}

#[cfg(not(windows))]
fn is_system(_metadata: &Metadata) -> bool {
    false
}

#[cfg(windows)]
fn is_reparse_point(metadata: &Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_reparse_point(_metadata: &Metadata) -> bool {
    false
}

/// How a visible entry should be presented to a caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    Directory,
    Media,
    Subtitle,
    Other,
}

/// A visible, browsable entry in the current directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: OsString,
    pub path: PathBuf,
    pub kind: EntryKind,
}

/// Turn a raw entry into a browsable one. Hidden/system entries, links and
/// reparse points are dropped, so following a link or a loop is impossible.
fn classify_entry(raw: &RawEntry, parent: &Path) -> Option<Entry> {
    if raw.hidden || raw.system || raw.reparse_point || raw.file_type == RawFileType::Link {
        return None;
    }
    let path = parent.join(&raw.name);
    let kind = match raw.file_type {
        RawFileType::Directory => EntryKind::Directory,
        RawFileType::File if crate::subs::is_subtitle(&path) => EntryKind::Subtitle,
        RawFileType::File
            if crate::player::is_media(&path) && !crate::player::is_playlist(&path) =>
        {
            EntryKind::Media
        }
        RawFileType::File => EntryKind::Other,
        RawFileType::Link | RawFileType::Other => return None,
    };
    Some(Entry {
        name: raw.name.clone(),
        path,
        kind,
    })
}

/// Directories first, then case-insensitive name, with the original name as a
/// deterministic tie-break.
fn sort_entries(entries: &mut [Entry]) {
    entries.sort_by(|a, b| {
        (a.kind != EntryKind::Directory)
            .cmp(&(b.kind != EntryKind::Directory))
            .then_with(|| {
                a.name
                    .to_string_lossy()
                    .to_lowercase()
                    .cmp(&b.name.to_string_lossy().to_lowercase())
            })
            .then_with(|| a.name.cmp(&b.name))
    });
}

fn depth_below(root: &Path, path: &Path) -> Option<usize> {
    Some(path.strip_prefix(root).ok()?.components().count())
}

#[cfg(windows)]
fn is_offline(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        // ERROR_BAD_NETPATH, UNEXP_NET_ERR, NETNAME_DELETED, BAD_NET_NAME,
        // NO_NETWORK, NETWORK_UNREACHABLE
        Some(53 | 59 | 64 | 67 | 1222 | 1231)
    )
}

#[cfg(not(windows))]
fn is_offline(_error: &io::Error) -> bool {
    false
}

fn map_io_error(error: &io::Error) -> BrowserError {
    if is_offline(error) {
        return BrowserError::Offline;
    }
    match error.kind() {
        io::ErrorKind::PermissionDenied => BrowserError::AccessDenied,
        io::ErrorKind::NotFound => BrowserError::NotFound,
        _ => BrowserError::Unavailable,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NavMode {
    New,
    Back,
    Forward,
}

/// State for one browsing session. All paths stay at or below `root`.
#[derive(Debug)]
pub struct SmbBrowser<R = FsDirectoryReader> {
    reader: R,
    root: PathBuf,
    current: PathBuf,
    entries: Vec<Entry>,
    cursor: Option<usize>,
    back: Vec<PathBuf>,
    forward: Vec<PathBuf>,
    limits: BrowseLimits,
    error: Option<BrowserError>,
}

impl SmbBrowser<FsDirectoryReader> {
    /// Open a validated SMB source with the default filesystem reader and limits.
    pub fn open(source: &Path) -> Result<Self, BrowserError> {
        Self::open_with(FsDirectoryReader, source, BrowseLimits::default())
    }
}

impl<R: DirectoryReader> SmbBrowser<R> {
    /// Open a validated SMB source with a custom reader and limits.
    pub fn open_with(reader: R, source: &Path, limits: BrowseLimits) -> Result<Self, BrowserError> {
        let root = normalize_share(source)?;
        Self::from_root(reader, root, limits)
    }

    /// Start at a root that is already normalized. Used with real temporary
    /// directories in tests; SMB sources should go through [`Self::open_with`].
    pub fn from_root(reader: R, root: PathBuf, limits: BrowseLimits) -> Result<Self, BrowserError> {
        let mut browser = Self {
            reader,
            root,
            current: PathBuf::new(),
            entries: Vec::new(),
            cursor: None,
            back: Vec::new(),
            forward: Vec::new(),
            limits,
            error: None,
        };
        browser.current = browser.root.clone();
        browser.load()?;
        Ok(browser)
    }

    fn load(&mut self) -> Result<(), BrowserError> {
        let raw = self
            .reader
            .read_dir(&self.current)
            .map_err(|error| map_io_error(&error))?;
        if raw.len() > self.limits.max_entries {
            return Err(BrowserError::Entries {
                max_entries: self.limits.max_entries,
            });
        }
        let mut entries = Vec::with_capacity(raw.len());
        for item in &raw {
            if let Some(entry) = classify_entry(item, &self.current) {
                entries.push(entry);
            }
        }
        sort_entries(&mut entries);
        self.entries = entries;
        self.cursor = (!self.entries.is_empty()).then_some(0);
        Ok(())
    }

    fn perform(&mut self, next: PathBuf, mode: NavMode) -> Result<(), BrowserError> {
        let depth = depth_below(&self.root, &next).ok_or(BrowserError::InvalidSource)?;
        if depth > self.limits.max_depth {
            return Err(BrowserError::Depth {
                max_depth: self.limits.max_depth,
            });
        }
        let previous = std::mem::replace(&mut self.current, next);
        match self.load() {
            Ok(()) => {
                match mode {
                    NavMode::New => {
                        self.back.push(previous);
                        self.forward.clear();
                    }
                    NavMode::Back => self.forward.push(previous),
                    NavMode::Forward => self.back.push(previous),
                }
                self.error = None;
                Ok(())
            }
            Err(error) => {
                self.current = previous;
                self.error = Some(error.clone());
                Err(error)
            }
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn current(&self) -> &Path {
        &self.current
    }

    /// Parent directory, clamped to the share root (`None` at the root).
    pub fn parent(&self) -> Option<&Path> {
        if self.current == self.root {
            None
        } else {
            self.current.parent()
        }
    }

    /// Root-to-current path list, including both ends.
    pub fn breadcrumb(&self) -> Vec<PathBuf> {
        let mut parts = vec![self.current.clone()];
        let mut last = self.current.clone();
        while last != self.root {
            match last.parent() {
                Some(parent) if parent != last => {
                    last = parent.to_path_buf();
                    parts.push(last.clone());
                }
                _ => break,
            }
        }
        parts.reverse();
        parts
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn cursor(&self) -> Option<usize> {
        self.cursor
    }

    pub fn selected(&self) -> Option<&Entry> {
        self.cursor.and_then(|index| self.entries.get(index))
    }

    /// Set the cursor, ignoring out-of-range indices.
    pub fn select(&mut self, index: usize) {
        if index < self.entries.len() {
            self.cursor = Some(index);
        }
    }

    pub fn error(&self) -> Option<&BrowserError> {
        self.error.as_ref()
    }

    pub fn clear_error(&mut self) {
        self.error = None;
    }

    pub fn can_go_up(&self) -> bool {
        self.parent().is_some()
    }

    pub fn can_go_back(&self) -> bool {
        !self.back.is_empty()
    }

    pub fn can_go_forward(&self) -> bool {
        !self.forward.is_empty()
    }

    /// Enter a listed directory by index. Non-directories and unknown indices are no-ops.
    pub fn enter_index(&mut self, index: usize) -> Result<(), BrowserError> {
        let Some(entry) = self.entries.get(index).cloned() else {
            return Ok(());
        };
        if entry.kind != EntryKind::Directory {
            return Ok(());
        }
        self.perform(entry.path, NavMode::New)
    }

    /// Enter a listed directory by name.
    pub fn enter_name(&mut self, name: &str) -> Result<(), BrowserError> {
        match self.entries.iter().position(|entry| {
            entry.kind == EntryKind::Directory && entry.name.to_string_lossy() == name
        }) {
            Some(index) => self.enter_index(index),
            None => Ok(()),
        }
    }

    pub fn go_up(&mut self) -> Result<(), BrowserError> {
        match self.parent() {
            Some(parent) => self.perform(parent.to_path_buf(), NavMode::New),
            None => Ok(()),
        }
    }

    pub fn back(&mut self) -> Result<(), BrowserError> {
        let Some(next) = self.back.pop() else {
            return Ok(());
        };
        if let Err(error) = self.perform(next.clone(), NavMode::Back) {
            self.back.push(next);
            return Err(error);
        }
        Ok(())
    }

    pub fn forward(&mut self) -> Result<(), BrowserError> {
        let Some(next) = self.forward.pop() else {
            return Ok(());
        };
        if let Err(error) = self.perform(next.clone(), NavMode::Forward) {
            self.forward.push(next);
            return Err(error);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            loop {
                let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir()
                    .join(format!("nova-smb-browser-{}-{id}", std::process::id()));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("create temp directory: {error}"),
                }
            }
        }

        fn root(&self) -> PathBuf {
            self.0.clone()
        }

        fn file(&self, name: &str) {
            let path = self.0.join(name);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, b"data").unwrap();
        }

        fn dir(&self, name: &str) {
            fs::create_dir_all(self.0.join(name)).unwrap();
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn browser(root: PathBuf) -> SmbBrowser {
        SmbBrowser::from_root(FsDirectoryReader, root, BrowseLimits::default()).unwrap()
    }

    fn kinds(browser: &SmbBrowser) -> Vec<(String, EntryKind)> {
        browser
            .entries()
            .iter()
            .map(|entry| (entry.name.to_string_lossy().into_owned(), entry.kind))
            .collect()
    }

    #[test]
    fn listing_is_sorted_directories_first_then_case_insensitive() {
        let temp = TempDir::new();
        temp.file("zebra.mkv");
        temp.file("Apple.mp4");
        temp.file("banana.mp3");
        temp.dir("videos");
        temp.dir("Archive");

        let browser = browser(temp.root());
        assert_eq!(
            kinds(&browser),
            vec![
                ("Archive".into(), EntryKind::Directory),
                ("videos".into(), EntryKind::Directory),
                ("Apple.mp4".into(), EntryKind::Media),
                ("banana.mp3".into(), EntryKind::Media),
                ("zebra.mkv".into(), EntryKind::Media),
            ]
        );
    }

    #[test]
    fn entries_are_classified_and_playlists_are_not_media() {
        let temp = TempDir::new();
        temp.file("film.MKV");
        temp.file("song.flac");
        temp.file("movie.srt");
        temp.file("movie.vtt");
        temp.file("list.m3u");
        temp.file("stream.m3u8");
        temp.file("notes.txt");
        temp.dir("folder");

        let browser = browser(temp.root());
        assert_eq!(
            kinds(&browser),
            vec![
                ("folder".into(), EntryKind::Directory),
                ("film.MKV".into(), EntryKind::Media),
                ("list.m3u".into(), EntryKind::Other),
                ("movie.srt".into(), EntryKind::Subtitle),
                ("movie.vtt".into(), EntryKind::Subtitle),
                ("notes.txt".into(), EntryKind::Other),
                ("song.flac".into(), EntryKind::Media),
                ("stream.m3u8".into(), EntryKind::Other),
            ]
        );
    }

    #[test]
    fn hidden_entries_and_links_are_not_listed() {
        let temp = TempDir::new();
        temp.file("keep.mp4");
        temp.file(".hidden/secret.mkv");
        temp.dir("visible");
        temp.file("visible/inner.mp4");
        let link = temp.root().join("linked");
        let made = {
            #[cfg(windows)]
            {
                std::os::windows::fs::symlink_dir(temp.root().join("visible"), &link)
            }
            #[cfg(not(windows))]
            {
                std::os::unix::fs::symlink(temp.root().join("visible"), &link)
            }
        };
        if made.is_err() {
            eprintln!("skipping link assertions: creating a link is not permitted here");
            return;
        }

        let browser = browser(temp.root());
        assert_eq!(
            kinds(&browser),
            vec![
                ("visible".into(), EntryKind::Directory),
                ("keep.mp4".into(), EntryKind::Media),
            ]
        );
    }

    #[cfg(windows)]
    #[test]
    fn hidden_and_system_attributes_are_skipped() {
        use std::os::windows::ffi::OsStrExt;

        unsafe extern "system" {
            fn SetFileAttributesW(file_name: *const u16, attributes: u32) -> i32;
        }

        let temp = TempDir::new();
        temp.file("keep.mp4");
        temp.dir("vault");
        temp.file("vault/secret.mkv");
        let wide: Vec<u16> = temp
            .root()
            .join("vault")
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect();
        assert_ne!(unsafe { SetFileAttributesW(wide.as_ptr(), 0x2 | 0x4) }, 0);

        let browser = browser(temp.root());
        assert_eq!(kinds(&browser), vec![("keep.mp4".into(), EntryKind::Media)]);
    }

    #[test]
    fn navigation_tracks_parent_breadcrumb_and_history() {
        let temp = TempDir::new();
        temp.file("top.mp4");
        temp.dir("one/two");
        temp.file("one/one.mp4");
        temp.file("one/two/deep.mp4");

        let mut browser = browser(temp.root());
        let root = temp.root();
        assert_eq!(browser.root(), root);
        assert_eq!(browser.current(), root);
        assert_eq!(browser.parent(), None);
        assert_eq!(browser.breadcrumb(), vec![root.clone()]);
        assert!(!browser.can_go_up());
        assert!(!browser.can_go_back());
        assert!(!browser.can_go_forward());

        browser.enter_name("one").unwrap();
        let one = root.join("one");
        assert_eq!(browser.current(), one);
        assert_eq!(browser.parent(), Some(root.as_path()));
        assert_eq!(browser.breadcrumb(), vec![root.clone(), one.clone()]);
        assert!(browser.can_go_up());
        assert!(browser.can_go_back());
        assert!(!browser.can_go_forward());
        assert_eq!(
            kinds(&browser),
            vec![
                ("two".into(), EntryKind::Directory),
                ("one.mp4".into(), EntryKind::Media),
            ]
        );

        browser.enter_index(0).unwrap(); // "two" sorts first
        assert_eq!(browser.current(), one.join("two"));
        assert_eq!(
            browser.breadcrumb(),
            vec![root.clone(), one.clone(), one.join("two")]
        );

        browser.back().unwrap();
        assert_eq!(browser.current(), one);
        assert!(browser.can_go_forward());
        browser.back().unwrap();
        assert_eq!(browser.current(), root);
        assert!(!browser.can_go_back());

        browser.forward().unwrap();
        assert_eq!(browser.current(), one);
        browser.forward().unwrap();
        assert_eq!(browser.current(), one.join("two"));
        assert!(!browser.can_go_forward());

        browser.go_up().unwrap();
        assert_eq!(browser.current(), one);
        // A fresh navigation drops forward history.
        assert!(!browser.can_go_forward());

        browser.go_up().unwrap();
        assert_eq!(browser.current(), root);
        browser.go_up().unwrap(); // clamped at the share root
        assert_eq!(browser.current(), root);
    }

    #[test]
    fn cursor_tracks_selection_and_resets_on_navigation() {
        let temp = TempDir::new();
        temp.file("a.mp4");
        temp.file("b.mkv");
        temp.dir("sub");
        temp.file("sub/c.mp4");

        let mut browser = browser(temp.root());
        assert_eq!(browser.cursor(), Some(0));
        browser.select(2);
        assert_eq!(browser.selected().unwrap().name, "b.mkv");
        browser.select(99); // out of range is ignored
        assert_eq!(browser.cursor(), Some(2));

        browser.enter_name("sub").unwrap();
        assert_eq!(browser.cursor(), Some(0));
        assert_eq!(browser.selected().unwrap().name, "c.mp4");
    }

    #[test]
    fn empty_share_has_no_entries_or_selection() {
        let temp = TempDir::new();
        let browser = browser(temp.root());
        assert!(browser.entries().is_empty());
        assert_eq!(browser.cursor(), None);
        assert_eq!(browser.selected(), None);
        assert_eq!(browser.breadcrumb(), vec![temp.root()]);
        assert!(!browser.can_go_up());
        assert!(browser.error().is_none());
    }

    #[test]
    fn entry_limit_is_an_error_not_a_truncation() {
        let temp = TempDir::new();
        temp.file("a.mp4");
        temp.file("b.mkv");
        temp.file("notes.txt");
        let limits = BrowseLimits {
            max_entries: 2,
            ..BrowseLimits::default()
        };
        assert_eq!(
            SmbBrowser::from_root(FsDirectoryReader, temp.root(), limits).unwrap_err(),
            BrowserError::Entries { max_entries: 2 }
        );
    }

    #[test]
    fn depth_limit_blocks_descending_past_the_root() {
        let temp = TempDir::new();
        temp.dir("one/two");
        let limits = BrowseLimits {
            max_depth: 1,
            ..BrowseLimits::default()
        };
        let mut browser = SmbBrowser::from_root(FsDirectoryReader, temp.root(), limits).unwrap();
        browser.enter_name("one").unwrap();
        assert_eq!(browser.current(), temp.root().join("one"));

        assert_eq!(
            browser.enter_name("two").unwrap_err(),
            BrowserError::Depth { max_depth: 1 }
        );
        assert_eq!(browser.current(), temp.root().join("one"));
    }

    struct FakeReader {
        entries: Vec<RawEntry>,
        fail_path: Option<PathBuf>,
        error: io::Error,
    }

    impl FakeReader {
        fn failing(path: PathBuf, error: io::Error) -> Self {
            Self {
                entries: vec![RawEntry {
                    name: "locked".into(),
                    file_type: RawFileType::Directory,
                    hidden: false,
                    system: false,
                    reparse_point: false,
                }],
                fail_path: Some(path),
                error,
            }
        }
    }

    impl DirectoryReader for FakeReader {
        fn read_dir(&self, path: &Path) -> io::Result<Vec<RawEntry>> {
            if self.fail_path.as_deref() == Some(path) {
                // Realistic readers may include credentials in their messages.
                return Err(io::Error::new(
                    self.error.kind(),
                    format!("user=alice password=top-secret: {}", self.error),
                ));
            }
            Ok(self.entries.clone())
        }
    }

    #[test]
    fn access_denied_is_recorded_without_changing_location() {
        let temp = TempDir::new();
        let locked = temp.root().join("locked");
        let reader = FakeReader::failing(locked.clone(), io::ErrorKind::PermissionDenied.into());
        let mut browser =
            SmbBrowser::from_root(reader, temp.root(), BrowseLimits::default()).unwrap();

        assert_eq!(
            browser.enter_name("locked").unwrap_err(),
            BrowserError::AccessDenied
        );
        assert_eq!(browser.current(), temp.root());
        assert_eq!(browser.error(), Some(&BrowserError::AccessDenied));
        assert!(!browser.can_go_back()); // failed navigation is not recorded
        assert!(!browser.error().unwrap().to_string().contains("alice"));
        assert!(!browser.error().unwrap().to_string().contains("top-secret"));
        browser.clear_error();
        assert!(browser.error().is_none());
    }

    #[test]
    fn not_found_and_offline_errors_are_mapped() {
        let temp = TempDir::new();
        let locked = temp.root().join("locked");

        let reader = FakeReader::failing(locked, io::ErrorKind::NotFound.into());
        let mut browser =
            SmbBrowser::from_root(reader, temp.root(), BrowseLimits::default()).unwrap();
        assert_eq!(
            browser.enter_name("locked").unwrap_err(),
            BrowserError::NotFound
        );

        #[cfg(windows)]
        {
            // ERROR_BAD_NETPATH and ERROR_NO_NETWORK; keep the OS code intact.
            for code in [53, 1222] {
                assert_eq!(
                    map_io_error(&io::Error::from_raw_os_error(code)),
                    BrowserError::Offline,
                    "os error {code}"
                );
            }
        }
    }

    #[test]
    fn share_paths_are_built_and_normalized_without_credentials() {
        let expected = PathBuf::from(r"\\server\share\Movies\film.mkv");
        assert_eq!(
            build_share_path("server", "share", Path::new(r"Movies\film.mkv")).unwrap(),
            expected
        );
        assert_eq!(
            build_share_path("server", "share", Path::new("Movies/film.mkv")).unwrap(),
            expected
        );
        let normalized =
            normalize_share(Path::new("smb://alice:top-secret@server/share/Movies")).unwrap();
        assert_eq!(normalized, PathBuf::from(r"\\server\share\Movies"));
        let shown = normalized.to_string_lossy();
        assert!(!shown.contains("alice"));
        assert!(!shown.contains("top-secret"));
    }

    #[test]
    fn invalid_shares_and_traversal_are_rejected() {
        for source in [
            r"C:\Media",
            r"\\server",
            r"\\server\share\..\secret",
            "smb://bad host/share",
            "smb://server/share?token=secret",
        ] {
            assert_eq!(
                normalize_share(Path::new(source)).unwrap_err(),
                BrowserError::InvalidSource,
                "{source}"
            );
        }
        assert_eq!(
            build_share_path("server", "share", Path::new("../secret")).unwrap_err(),
            BrowserError::InvalidSource
        );
    }
}

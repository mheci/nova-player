//! Storage-free scanner for library folder sources.
//!
//! Walks the roots recursively and returns media paths; nothing is indexed or
//! persisted. Playlists, subtitle sidecars, hidden/system folders and links are
//! excluded. Depth and result-count limits fail loudly instead of truncating.

use std::collections::HashSet;
use std::fmt;
use std::fs::{self, Metadata};
use std::io;
use std::path::{Path, PathBuf};

use crate::player::{is_media, is_playlist, path_key};
use crate::subs::is_subtitle;

/// Default maximum descent below a root; 0 means files directly in the root only.
pub const DEFAULT_MAX_DEPTH: usize = 32;
/// Default maximum number of distinct media paths in one scan.
pub const DEFAULT_MAX_ENTRIES: usize = 100_000;

/// Caps applied to a scan. Descending past `max_depth` or finding more than
/// `max_entries` distinct media files is an error, not a silent truncation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanLimits {
    pub max_depth: usize,
    pub max_entries: usize,
}

impl Default for ScanLimits {
    fn default() -> Self {
        Self {
            max_depth: DEFAULT_MAX_DEPTH,
            max_entries: DEFAULT_MAX_ENTRIES,
        }
    }
}

#[derive(Debug)]
pub enum ScanError {
    Io { path: PathBuf, source: io::Error },
    Depth { path: PathBuf, max_depth: usize },
    Entries { max_entries: usize },
}

impl fmt::Display for ScanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Self::Depth { path, max_depth } => {
                write!(
                    f,
                    "maximum scan depth {max_depth} exceeded at {}",
                    path.display()
                )
            }
            Self::Entries { max_entries } => {
                write!(f, "scan entry limit {max_entries} exceeded")
            }
        }
    }
}

impl std::error::Error for ScanError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Scan library roots with the default limits.
pub fn scan(roots: &[PathBuf]) -> Result<Vec<PathBuf>, ScanError> {
    scan_with(roots, ScanLimits::default())
}

/// Return the media files under `roots`, sorted deterministically and deduplicated.
pub fn scan_with(roots: &[PathBuf], limits: ScanLimits) -> Result<Vec<PathBuf>, ScanError> {
    let mut ordered_roots = roots.to_vec();
    ordered_roots.sort_by(|a, b| path_key(a).cmp(&path_key(b)).then_with(|| a.cmp(b)));

    let mut state = ScanState {
        limits,
        visited_dirs: HashSet::new(),
        seen_files: HashSet::new(),
        paths: Vec::new(),
    };
    for root in &ordered_roots {
        state.walk_root(root)?;
    }
    state
        .paths
        .sort_by(|a, b| path_key(a).cmp(&path_key(b)).then_with(|| a.cmp(b)));
    Ok(state.paths)
}

struct ScanState {
    limits: ScanLimits,
    visited_dirs: HashSet<String>,
    seen_files: HashSet<String>,
    paths: Vec<PathBuf>,
}

impl ScanState {
    fn walk_root(&mut self, root: &Path) -> Result<(), ScanError> {
        let metadata = fs::symlink_metadata(root).map_err(|source| ScanError::Io {
            path: root.into(),
            source,
        })?;
        // An explicitly chosen link is not a source in its own right; its target
        // belongs to whichever root actually contains it.
        if is_link(&metadata) {
            return Ok(());
        }
        self.walk(root, 0)
    }

    fn walk(&mut self, dir: &Path, depth: usize) -> Result<(), ScanError> {
        // Canonical paths make overlapping roots and linked directories safe to
        // revisit; a folder is only walked once per scan.
        let identity = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        if !self.visited_dirs.insert(path_key(&identity)) {
            return Ok(());
        }

        let mut entries = Vec::new();
        for entry in fs::read_dir(dir).map_err(|source| ScanError::Io {
            path: dir.into(),
            source,
        })? {
            entries.push(entry.map_err(|source| ScanError::Io {
                path: dir.into(),
                source,
            })?);
        }
        entries.sort_by_key(|entry| entry.file_name());

        for entry in entries {
            let path = entry.path();
            let metadata = entry.metadata().map_err(|source| ScanError::Io {
                path: path.clone(),
                source,
            })?;
            if is_hidden_or_system(&path, &metadata) || is_link(&metadata) {
                continue;
            }
            if metadata.is_dir() {
                let child_depth = depth + 1;
                if child_depth > self.limits.max_depth {
                    return Err(ScanError::Depth {
                        path,
                        max_depth: self.limits.max_depth,
                    });
                }
                self.walk(&path, child_depth)?;
            } else if metadata.is_file()
                && is_media(&path)
                && !is_playlist(&path)
                && !is_subtitle(&path)
                && self.seen_files.insert(path_key(&path))
            {
                if self.paths.len() >= self.limits.max_entries {
                    return Err(ScanError::Entries {
                        max_entries: self.limits.max_entries,
                    });
                }
                self.paths.push(path);
            }
        }
        Ok(())
    }
}

/// `DirEntry::metadata` does not follow links, so this also catches junctions and
/// other reparse points on Windows.
pub(crate) fn is_link(metadata: &Metadata) -> bool {
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
    #[cfg(windows)]
    {
        if metadata.file_type().is_symlink() {
            return true;
        }
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
}

#[cfg(any(windows, test))]
pub(crate) fn is_hidden_attrs(bits: u32) -> bool {
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
    const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;
    bits & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM) != 0
}

pub(crate) fn is_hidden_or_system(path: &Path, metadata: &Metadata) -> bool {
    if path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with('.'))
    {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        is_hidden_attrs(metadata.file_attributes())
    }
    #[cfg(not(windows))]
    {
        let _ = metadata;
        false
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
        fn new(label: &str) -> Self {
            loop {
                let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir()
                    .join(format!("nova-scan-{label}-{}-{id}", std::process::id()));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("create temp directory: {e}"),
                }
            }
        }

        fn file(&self, name: &str) -> PathBuf {
            let path = self.0.join(name);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&path, b"media").unwrap();
            path
        }

        fn dir(&self, name: &str) -> PathBuf {
            let path = self.0.join(name);
            fs::create_dir(&path).unwrap();
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn nested_scan_is_sorted_and_deterministic() {
        let temp = TempDir::new("nested");
        temp.file("b.mp3");
        temp.file("a.mkv");
        temp.file("nested/deep.mp4");
        temp.file("nested/deeper/song.flac");
        temp.file("notes.txt");

        let expected = vec![
            temp.0.join("a.mkv"),
            temp.0.join("b.mp3"),
            temp.0.join("nested/deep.mp4"),
            temp.0.join("nested/deeper/song.flac"),
        ];
        let roots = vec![temp.0.clone()];
        assert_eq!(scan(&roots).unwrap(), expected);
        assert_eq!(scan(&roots).unwrap(), scan(&roots).unwrap());

        let repeated = vec![temp.0.clone(), temp.0.clone()];
        assert_eq!(scan(&repeated).unwrap(), expected);
    }

    #[test]
    fn ignores_playlists_sidecars_non_media_and_dot_dirs() {
        let temp = TempDir::new("ignored");
        let keep = temp.file("keep.mp4");
        temp.file("list.m3u");
        temp.file("live.m3u8");
        temp.file("movie.srt");
        temp.file("movie.vtt");
        temp.file("notes.txt");
        temp.file(".git/secret.mp4");
        temp.file(".cache/secret2.mkv");

        assert_eq!(scan(std::slice::from_ref(&temp.0)).unwrap(), vec![keep]);
    }

    #[test]
    fn hidden_and_system_attribute_bits_are_detected() {
        assert!(!is_hidden_attrs(0));
        assert!(is_hidden_attrs(0x2));
        assert!(is_hidden_attrs(0x4));
        assert!(is_hidden_attrs(0x2 | 0x4));
        assert!(!is_hidden_attrs(0x1));
        assert!(!is_hidden_attrs(0x20));
    }

    #[cfg(windows)]
    #[test]
    fn skips_hidden_and_system_directories() {
        use std::os::windows::ffi::OsStrExt;

        unsafe extern "system" {
            fn SetFileAttributesW(file_name: *const u16, attributes: u32) -> i32;
        }

        let temp = TempDir::new("hidden");
        let keep = temp.file("keep.mp4");
        let hidden = temp.dir("vault");
        temp.file("vault/secret.mp4");
        let wide: Vec<u16> = hidden.as_os_str().encode_wide().chain(Some(0)).collect();
        // FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM
        assert_ne!(unsafe { SetFileAttributesW(wide.as_ptr(), 0x2 | 0x4) }, 0);

        assert_eq!(scan(std::slice::from_ref(&temp.0)).unwrap(), vec![keep]);
    }

    #[test]
    fn skips_linked_directories_and_link_roots() {
        let temp = TempDir::new("links");
        let keep = temp.file("real/keep.mp4");
        let link = temp.0.join("linked");
        let linked = {
            #[cfg(windows)]
            {
                std::os::windows::fs::symlink_dir(temp.0.join("real"), &link)
            }
            #[cfg(not(windows))]
            {
                std::os::unix::fs::symlink(temp.0.join("real"), &link)
            }
        };
        if linked.is_err() {
            eprintln!("skipping link assertions: creating a link is not permitted here");
            return;
        }

        assert_eq!(scan(std::slice::from_ref(&temp.0)).unwrap(), vec![keep]);
        assert!(scan(&[link]).unwrap().is_empty());
    }

    #[test]
    fn dedupes_across_overlapping_roots() {
        let temp = TempDir::new("dupes");
        let a = temp.file("a.mp4");
        let b = temp.file("b.mkv");
        let c = temp.file("nested/c.mp4");
        let nested = temp.0.join("nested");

        let roots = vec![temp.0.clone(), nested, temp.0.clone()];
        let expected = vec![a, b, c];
        assert_eq!(scan(&roots).unwrap(), expected);

        #[cfg(windows)]
        {
            let upper = PathBuf::from(temp.0.to_string_lossy().to_uppercase());
            let mut mixed_case = roots;
            mixed_case.push(upper);
            let found = scan(&mixed_case).unwrap();
            // The winning path keeps the casing of the root it came from.
            let keys: Vec<String> = found.iter().map(|p| path_key(p)).collect();
            let expected_keys: Vec<String> = expected.iter().map(|p| path_key(p)).collect();
            assert_eq!(keys, expected_keys);
        }
    }

    #[test]
    fn missing_root_is_an_error() {
        let temp = TempDir::new("missing");
        let missing = temp.0.join("gone");
        match scan(std::slice::from_ref(&missing)).unwrap_err() {
            ScanError::Io { path, source } => {
                assert_eq!(path, missing);
                assert_eq!(source.kind(), io::ErrorKind::NotFound);
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn depth_cap_is_an_error_not_a_silent_skip() {
        let temp = TempDir::new("depth");
        let top = temp.file("top.mp4");
        let one = temp.file("one/deep.mp4");
        let limits = ScanLimits {
            max_depth: 1,
            ..ScanLimits::default()
        };
        assert_eq!(
            scan_with(std::slice::from_ref(&temp.0), limits).unwrap(),
            vec![one, top]
        );

        let too_deep = temp.dir("one/two");
        match scan_with(std::slice::from_ref(&temp.0), limits).unwrap_err() {
            ScanError::Depth { path, max_depth } => {
                assert_eq!(max_depth, 1);
                assert_eq!(path, too_deep);
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn entry_cap_is_an_error_and_duplicates_do_not_consume_it() {
        let temp = TempDir::new("entries");
        temp.file("a.mp4");
        temp.file("b.mp4");
        let roots = vec![temp.0.clone(), temp.0.clone()];
        let limits = ScanLimits {
            max_entries: 2,
            ..ScanLimits::default()
        };
        assert_eq!(scan_with(&roots, limits).unwrap().len(), 2);

        temp.file("c.mp4");
        assert!(matches!(
            scan_with(&roots, limits).unwrap_err(),
            ScanError::Entries { max_entries: 2 }
        ));
    }
}

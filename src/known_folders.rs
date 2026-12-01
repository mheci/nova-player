//! UI-free discovery of Windows user folders and media-bearing library roots.
//!
//! All environment access goes through [`FolderSource`], so the ranking and
//! validation model can be tested with an in-memory source. The Windows adapter
//! asks the shell for the real (possibly OneDrive-redirected) paths and falls
//! back to `USERPROFILE` when the shell has no answer.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::library_scan::{self, ScanLimits};
use crate::player::path_key;

/// Resolution order; also the tie-break order when two folders share a path.
pub const KNOWN_FOLDERS: [KnownFolder; 6] = [
    KnownFolder::Videos,
    KnownFolder::Music,
    KnownFolder::Pictures,
    KnownFolder::Downloads,
    KnownFolder::Desktop,
    KnownFolder::OneDrive,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum KnownFolder {
    Videos,
    Music,
    Pictures,
    Downloads,
    Desktop,
    OneDrive,
}

impl KnownFolder {
    pub fn name(self) -> &'static str {
        match self {
            Self::Videos => "Videos",
            Self::Music => "Music",
            Self::Pictures => "Pictures",
            Self::Downloads => "Downloads",
            Self::Desktop => "Desktop",
            Self::OneDrive => "OneDrive",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathStatus {
    Ready,
    Missing,
    Unwritable,
}

impl PathStatus {
    pub fn is_ready(self) -> bool {
        self == Self::Ready
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MediaSummary {
    pub files: usize,
    pub bytes: u64,
}

/// Bounded discovery: `max_roots` suggestions, each from a scan capped at
/// `max_depth` levels and `max_entries` files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiscoveryLimits {
    pub max_roots: usize,
    pub max_depth: usize,
    pub max_entries: usize,
}

impl Default for DiscoveryLimits {
    fn default() -> Self {
        Self {
            max_roots: KNOWN_FOLDERS.len(),
            max_depth: 3,
            max_entries: 2_000,
        }
    }
}

/// Everything discovery needs from the environment. Every method is pure from
/// the model's point of view: fakes can answer from memory without touching a disk.
pub trait FolderSource {
    fn known_folder(&self, folder: KnownFolder) -> Option<PathBuf>;
    fn status(&self, path: &Path) -> PathStatus;
    /// Media files and their total size under `path`, or `None` when the scan
    /// is not possible or exceeds the supplied caps.
    fn probe(&self, path: &Path, limits: ScanLimits) -> Option<MediaSummary>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderResolution {
    pub folder: KnownFolder,
    pub path: Option<PathBuf>,
    pub status: PathStatus,
    /// True when this folder lives inside the OneDrive root.
    pub one_drive_redirect: bool,
    /// First folder in [`KNOWN_FOLDERS`] that resolved to the same path.
    pub duplicate_of: Option<KnownFolder>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootSuggestion {
    pub folder: KnownFolder,
    pub path: PathBuf,
    pub summary: MediaSummary,
    pub one_drive_redirect: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Discovery {
    pub folders: Vec<FolderResolution>,
    pub suggestions: Vec<RootSuggestion>,
}

impl Discovery {
    pub fn is_empty(&self) -> bool {
        self.suggestions.is_empty()
    }
}

/// Resolve, validate, deduplicate and rank all known folders.
pub fn discover(source: &impl FolderSource, limits: DiscoveryLimits) -> Discovery {
    let resolved: Vec<(KnownFolder, PathBuf)> = KNOWN_FOLDERS
        .iter()
        .filter_map(|&folder| source.known_folder(folder).map(|path| (folder, path)))
        .collect();
    let one_drive = resolved
        .iter()
        .find(|(folder, _)| *folder == KnownFolder::OneDrive)
        .map(|(_, path)| path);

    let mut by_path: BTreeMap<String, KnownFolder> = BTreeMap::new();
    let mut folders = Vec::with_capacity(KNOWN_FOLDERS.len());
    for folder in KNOWN_FOLDERS {
        let path = resolved
            .iter()
            .find(|(candidate, _)| *candidate == folder)
            .map(|(_, path)| path.clone());
        let (status, redirect, duplicate_of) = match &path {
            None => (PathStatus::Missing, false, None),
            Some(path) => {
                let one_drive_redirect = one_drive
                    .is_some_and(|root| path_key(path) != path_key(root) && is_under(path, root));
                let key = path_key(path);
                let duplicate_of = by_path.insert(key, folder);
                (source.status(path), one_drive_redirect, duplicate_of)
            }
        };
        folders.push(FolderResolution {
            folder,
            path,
            status,
            one_drive_redirect: redirect,
            duplicate_of,
        });
    }

    let scan = ScanLimits {
        max_depth: limits.max_depth,
        max_entries: limits.max_entries,
    };
    let mut suggestions = Vec::new();
    for entry in &folders {
        if entry.duplicate_of.is_some() || !entry.status.is_ready() {
            continue;
        }
        let Some(path) = &entry.path else {
            continue;
        };
        let Some(summary) = source.probe(path, scan).filter(|s| s.files > 0) else {
            continue;
        };
        suggestions.push(RootSuggestion {
            folder: entry.folder,
            path: path.clone(),
            summary,
            one_drive_redirect: entry.one_drive_redirect,
        });
    }
    // Most media first; path key breaks ties so the result does not depend on
    // the order the shell returned folders in.
    suggestions.sort_by(|a, b| {
        (b.summary.files, b.summary.bytes)
            .cmp(&(a.summary.files, a.summary.bytes))
            .then_with(|| path_key(&a.path).cmp(&path_key(&b.path)))
    });
    suggestions.truncate(limits.max_roots);
    Discovery {
        folders,
        suggestions,
    }
}

fn is_under(path: &Path, root: &Path) -> bool {
    let path = path_key(path);
    let root = path_key(root);
    path.strip_prefix(&root)
        .is_some_and(|rest| rest.starts_with('\0'))
}

/// Real Windows folder source. Reads paths and metadata only; it never creates
/// folders, files or library entries.
#[cfg(windows)]
pub struct WindowsFolderSource;

#[cfg(windows)]
impl FolderSource for WindowsFolderSource {
    fn known_folder(&self, folder: KnownFolder) -> Option<PathBuf> {
        shell_path(folder).or_else(|| fallback_path(folder))
    }

    fn status(&self, path: &Path) -> PathStatus {
        let metadata = match fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => return PathStatus::Missing,
            Err(_) => return PathStatus::Unwritable,
        };
        if !metadata.is_dir() {
            return PathStatus::Unwritable;
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
            if metadata.file_attributes() & FILE_ATTRIBUTE_READONLY != 0 {
                return PathStatus::Unwritable;
            }
        }
        PathStatus::Ready
    }

    fn probe(&self, path: &Path, limits: ScanLimits) -> Option<MediaSummary> {
        let root = path.to_path_buf();
        // shortcut: roots over the cap are skipped, not partially ranked;
        // upgrade when large libraries need fractional suggestions.
        let files = library_scan::scan_with(std::slice::from_ref(&root), limits).ok()?;
        let mut bytes = 0u64;
        for file in &files {
            bytes = bytes.saturating_add(fs::metadata(file).ok()?.len());
        }
        Some(MediaSummary {
            files: files.len(),
            bytes,
        })
    }
}

#[cfg(windows)]
fn shell_path(folder: KnownFolder) -> Option<PathBuf> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{
        FOLDERID_Desktop, FOLDERID_Downloads, FOLDERID_Music, FOLDERID_OneDrive, FOLDERID_Pictures,
        FOLDERID_Videos, SHGetKnownFolderPath, KF_FLAG_DONT_VERIFY,
    };

    let id = match folder {
        KnownFolder::Videos => &FOLDERID_Videos,
        KnownFolder::Music => &FOLDERID_Music,
        KnownFolder::Pictures => &FOLDERID_Pictures,
        KnownFolder::Downloads => &FOLDERID_Downloads,
        KnownFolder::Desktop => &FOLDERID_Desktop,
        KnownFolder::OneDrive => &FOLDERID_OneDrive,
    };
    // DONT_VERIFY keeps the shell from creating a missing folder during discovery.
    let wide = unsafe { SHGetKnownFolderPath(id, KF_FLAG_DONT_VERIFY, None) }.ok()?;
    if wide.is_null() {
        return None;
    }
    let text = unsafe { wide.to_string() }.ok();
    unsafe { CoTaskMemFree(Some(wide.as_ptr().cast())) };
    let text = text?;
    (!text.is_empty()).then(|| PathBuf::from(text))
}

#[cfg(windows)]
fn fallback_path(folder: KnownFolder) -> Option<PathBuf> {
    if folder == KnownFolder::OneDrive {
        if let Some(root) = env::var_os("OneDrive") {
            return Some(PathBuf::from(root));
        }
    }
    let profile = env::var_os("USERPROFILE")?;
    let name = match folder {
        KnownFolder::OneDrive => "OneDrive",
        other => other.name(),
    };
    Some(PathBuf::from(profile).join(name))
}

#[cfg(not(windows))]
pub struct LinuxFolderSource;

#[cfg(not(windows))]
impl FolderSource for LinuxFolderSource {
    fn known_folder(&self, folder: KnownFolder) -> Option<PathBuf> {
        let home = env::var_os("HOME").map(PathBuf::from)?;
        let relative = match folder {
            KnownFolder::Videos => "Videos",
            KnownFolder::Music => "Music",
            KnownFolder::Pictures => "Pictures",
            KnownFolder::Downloads => "Downloads",
            KnownFolder::Desktop => "Desktop",
            KnownFolder::OneDrive => {
                return env::var_os("OneDrive").map(PathBuf::from);
            }
        };
        Some(home.join(relative))
    }

    fn status(&self, path: &Path) -> PathStatus {
        let metadata = match fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => return PathStatus::Missing,
            Err(_) => return PathStatus::Unwritable,
        };
        if !metadata.is_dir() {
            return PathStatus::Unwritable;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o200 == 0 {
                return PathStatus::Unwritable;
            }
        }
        PathStatus::Ready
    }

    fn probe(&self, path: &Path, limits: ScanLimits) -> Option<MediaSummary> {
        let root = path.to_path_buf();
        let files = library_scan::scan_with(std::slice::from_ref(&root), limits).ok()?;
        let mut bytes = 0u64;
        for file in &files {
            bytes = bytes.saturating_add(fs::metadata(file).ok()?.len());
        }
        Some(MediaSummary {
            files: files.len(),
            bytes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct FakeSource {
        paths: BTreeMap<KnownFolder, PathBuf>,
        statuses: BTreeMap<String, PathStatus>,
        summaries: BTreeMap<String, MediaSummary>,
        probes: AtomicUsize,
        last_limits: std::sync::Mutex<Option<ScanLimits>>,
    }

    impl FakeSource {
        fn new(folder: KnownFolder, path: &str) -> Self {
            Self::default().with(folder, path)
        }

        fn with(mut self, folder: KnownFolder, path: &str) -> Self {
            self.paths.insert(folder, PathBuf::from(path));
            self
        }

        fn status(mut self, path: &str, status: PathStatus) -> Self {
            self.statuses.insert(path_key(Path::new(path)), status);
            self
        }

        fn summary(mut self, path: &str, files: usize, bytes: u64) -> Self {
            self.summaries
                .insert(path_key(Path::new(path)), MediaSummary { files, bytes });
            self
        }
    }

    impl FolderSource for FakeSource {
        fn known_folder(&self, folder: KnownFolder) -> Option<PathBuf> {
            self.paths.get(&folder).cloned()
        }

        fn status(&self, path: &Path) -> PathStatus {
            self.statuses
                .get(&path_key(path))
                .copied()
                .unwrap_or(PathStatus::Ready)
        }

        fn probe(&self, path: &Path, limits: ScanLimits) -> Option<MediaSummary> {
            self.probes.fetch_add(1, Ordering::Relaxed);
            *self.last_limits.lock().unwrap() = Some(limits);
            self.summaries.get(&path_key(path)).copied()
        }
    }

    fn folder(discovery: &Discovery, folder: KnownFolder) -> &FolderResolution {
        discovery
            .folders
            .iter()
            .find(|entry| entry.folder == folder)
            .unwrap()
    }

    #[test]
    fn resolves_every_known_folder_in_a_stable_order() {
        let mut source = FakeSource::default();
        for folder in KNOWN_FOLDERS {
            source.paths.insert(
                folder,
                PathBuf::from(format!(r"C:\Users\A\{}", folder.name())),
            );
        }
        let discovery = discover(&source, DiscoveryLimits::default());

        assert_eq!(discovery.folders.len(), KNOWN_FOLDERS.len());
        let order: Vec<KnownFolder> = discovery.folders.iter().map(|f| f.folder).collect();
        assert_eq!(order, KNOWN_FOLDERS);
        assert!(discovery.folders.iter().all(|f| f.path.is_some()));
        assert!(discovery.folders.iter().all(|f| f.status.is_ready()));
        assert!(discovery.is_empty());
    }

    #[test]
    fn detects_onedrive_redirects_case_insensitively() {
        let source = FakeSource::default()
            .with(KnownFolder::OneDrive, r"C:\Users\A\OneDrive - Contoso")
            .with(KnownFolder::Videos, r"c:\users\a\ONEDRIVE - contoso\Videos")
            .with(KnownFolder::Music, r"C:\Users\A\Music");
        let discovery = discover(&source, DiscoveryLimits::default());

        assert!(folder(&discovery, KnownFolder::Videos).one_drive_redirect);
        assert!(!folder(&discovery, KnownFolder::Music).one_drive_redirect);
        assert!(!folder(&discovery, KnownFolder::OneDrive).one_drive_redirect);
    }

    #[test]
    fn missing_and_unwritable_paths_are_reported_not_suggested() {
        let source = FakeSource::new(KnownFolder::Downloads, r"C:\Users\A\Downloads")
            .with(KnownFolder::Desktop, r"C:\Users\A\Desktop")
            .status(r"C:\Users\A\Downloads", PathStatus::Missing)
            .status(r"C:\Users\A\Desktop", PathStatus::Unwritable)
            .summary(r"C:\Users\A\Downloads", 4, 400)
            .summary(r"C:\Users\A\Desktop", 4, 400);
        let discovery = discover(&source, DiscoveryLimits::default());

        assert_eq!(
            folder(&discovery, KnownFolder::Downloads).status,
            PathStatus::Missing
        );
        assert_eq!(
            folder(&discovery, KnownFolder::Desktop).status,
            PathStatus::Unwritable
        );
        assert!(discovery.is_empty());
        assert_eq!(source.probes.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn duplicate_paths_keep_the_first_folder_and_one_suggestion() {
        let source = FakeSource::new(KnownFolder::Videos, r"C:\Users\A\Videos")
            .with(KnownFolder::Pictures, r"c:\users\a\videos")
            .summary(r"C:\Users\A\Videos", 2, 20);
        let discovery = discover(&source, DiscoveryLimits::default());

        assert_eq!(
            folder(&discovery, KnownFolder::Pictures).duplicate_of,
            Some(KnownFolder::Videos)
        );
        assert_eq!(folder(&discovery, KnownFolder::Videos).duplicate_of, None);
        assert_eq!(discovery.suggestions.len(), 1);
        assert_eq!(discovery.suggestions[0].folder, KnownFolder::Videos);
    }

    #[test]
    fn suggestions_rank_by_count_then_size_and_respect_the_root_cap() {
        let source = FakeSource::new(KnownFolder::Videos, r"C:\Users\A\Videos")
            .with(KnownFolder::Music, r"C:\Users\A\Music")
            .with(KnownFolder::Pictures, r"C:\Users\A\Pictures")
            .summary(r"C:\Users\A\Videos", 3, 900)
            .summary(r"C:\Users\A\Music", 5, 100)
            .summary(r"C:\Users\A\Pictures", 5, 500);
        let limits = DiscoveryLimits {
            max_roots: 2,
            max_depth: 2,
            max_entries: 50,
        };
        let discovery = discover(&source, limits);

        let ranked: Vec<KnownFolder> = discovery.suggestions.iter().map(|s| s.folder).collect();
        assert_eq!(ranked, vec![KnownFolder::Pictures, KnownFolder::Music]);
        assert_eq!(discovery.suggestions[0].summary.bytes, 500);

        let scan = *source.last_limits.lock().unwrap();
        assert_eq!(
            scan,
            Some(ScanLimits {
                max_depth: 2,
                max_entries: 50
            })
        );
        assert_eq!(source.probes.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn empty_sources_and_empty_scans_produce_no_suggestions() {
        let empty = discover(&FakeSource::default(), DiscoveryLimits::default());
        assert!(empty.is_empty());
        assert!(empty
            .folders
            .iter()
            .all(|f| f.status == PathStatus::Missing));

        let no_media = discover(
            &FakeSource::new(KnownFolder::Videos, r"C:\Users\A\Videos").summary(
                r"C:\Users\A\Videos",
                0,
                0,
            ),
            DiscoveryLimits::default(),
        );
        assert!(no_media.is_empty());
    }

    #[test]
    fn fake_source_discovery_needs_no_filesystem_access() {
        let source = FakeSource::new(KnownFolder::Music, r"D:\Music").summary(r"D:\Music", 1, 1024);
        let discovery = discover(&source, DiscoveryLimits::default());

        assert_eq!(discovery.suggestions.len(), 1);
        assert_eq!(discovery.suggestions[0].path, PathBuf::from(r"D:\Music"));
        assert_eq!(
            discovery.suggestions[0].summary,
            MediaSummary {
                files: 1,
                bytes: 1024
            }
        );
    }
}

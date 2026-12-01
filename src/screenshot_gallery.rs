//! UI-free model for a gallery of saved screenshots.
//!
//! Scanning is bounded and non-recursive by default. Files are matched by their
//! extension (PNG, JPEG, WebP); dimensions come from an image *header* only,
//! never a full decode. The model holds paths and plans, not UI state: callers
//! execute [`OpenPlan`], [`RevealPlan`], [`RenamePlan`] and [`DeletePlan`]
//! themselves, and nothing here deletes a file or invokes a shell.

use std::collections::{BTreeSet, HashSet};
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use image::{ImageDecoder, ImageReader};

use crate::media_tools::civil_from_days;

pub const DEFAULT_MAX_ENTRIES: usize = 10_000;
pub const DEFAULT_MAX_RESULTS: usize = 2_000;
pub const DEFAULT_MAX_DEPTH: usize = 4;
pub const DEFAULT_MAX_HEADER_BYTES: u64 = 64 * 1024;
const DEFAULT_PAGE_SIZE: usize = 10;
const MAX_COLLISIONS: usize = 10_000;
const MAX_NAME_LEN: usize = 80;
const MAX_DIMENSION: u32 = 8192;
const TRASH_DIR: &str = ".nova-trash";

/// Bounds for one gallery. Exceeding a scan bound is an error, never a silent
/// truncation; an over-long query is truncated with [`Gallery::truncated`] set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanLimits {
    pub max_entries: usize,
    pub max_results: usize,
    pub max_depth: usize,
    pub max_header_bytes: u64,
    pub recursive: bool,
}

impl Default for ScanLimits {
    fn default() -> Self {
        Self {
            max_entries: DEFAULT_MAX_ENTRIES,
            max_results: DEFAULT_MAX_RESULTS,
            max_depth: DEFAULT_MAX_DEPTH,
            max_header_bytes: DEFAULT_MAX_HEADER_BYTES,
            recursive: false,
        }
    }
}

/// Static, path-free failure states suitable for direct display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GalleryError {
    InvalidRoot,
    NotFound,
    AccessDenied,
    Unavailable,
    TooManyEntries { max: usize },
    Depth { max: usize },
    OutsideRoot,
    UnknownScreenshot,
    MissingFile,
    NotSelected,
    NotConfirmed,
    InvalidName,
    Collision,
}

impl fmt::Display for GalleryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRoot => f.write_str("the screenshot directory is not a directory"),
            Self::NotFound => f.write_str("the screenshot directory was not found"),
            Self::AccessDenied => f.write_str("access to the screenshots was denied"),
            Self::Unavailable => f.write_str("the screenshots could not be read"),
            Self::TooManyEntries { max } => write!(f, "too many screenshots (limit {max})"),
            Self::Depth { max } => write!(f, "screenshot depth limit {max} exceeded"),
            Self::OutsideRoot => f.write_str("the path is outside the screenshot directory"),
            Self::UnknownScreenshot => f.write_str("the screenshot is not in this gallery"),
            Self::MissingFile => f.write_str("the screenshot no longer exists"),
            Self::NotSelected => f.write_str("no screenshot is selected"),
            Self::NotConfirmed => f.write_str("deletion was not explicitly confirmed"),
            Self::InvalidName => f.write_str("the new screenshot name is not valid"),
            Self::Collision => f.write_str("no free screenshot name could be found"),
        }
    }
}

impl std::error::Error for GalleryError {}

fn map_io(error: &io::Error) -> GalleryError {
    match error.kind() {
        io::ErrorKind::NotFound => GalleryError::NotFound,
        io::ErrorKind::PermissionDenied => GalleryError::AccessDenied,
        _ => GalleryError::Unavailable,
    }
}

/// UTC calendar date of a screenshot, used for grouping and date filters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GalleryDate {
    pub year: u32,
    pub month: u32,
    pub day: u32,
}

impl GalleryDate {
    fn from_time(time: SystemTime) -> Self {
        let secs = time
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let (year, month, day) = civil_from_days(secs.div_euclid(86_400));
        Self {
            year: year as u32,
            month,
            day,
        }
    }
}

impl fmt::Display for GalleryDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

/// Compact UTC stamp from [`crate::media_tools::utc_timestamp`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    pub date: GalleryDate,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
}

impl Stamp {
    fn from_compact(text: &str) -> Option<Self> {
        let digits = |at: usize, len: usize| -> Option<u32> {
            let part = text.get(at..at + len)?;
            if !part.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            part.parse().ok()
        };
        let (year, month, day) = (digits(0, 4)?, digits(4, 2)?, digits(6, 2)?);
        if text.as_bytes().get(8) != Some(&b'T') || !(1..=12).contains(&month) {
            return None;
        }
        let day_max = days_in_month(year, month);
        let (hour, minute, second) = (digits(9, 2)?, digits(11, 2)?, digits(13, 2)?);
        if !(1..=day_max).contains(&day) || hour > 23 || minute > 59 || second > 59 {
            return None;
        }
        Some(Self {
            date: GalleryDate { year, month, day },
            hour,
            minute,
            second,
        })
    }

    fn to_time(self) -> Option<SystemTime> {
        let days = days_from_civil(self.date.year as i64, self.date.month, self.date.day);
        let secs = days.checked_mul(86_400)?
            + i64::from(self.hour) * 3600
            + i64::from(self.minute) * 60
            + i64::from(self.second);
        let secs = u64::try_from(secs).ok()?;
        UNIX_EPOCH.checked_add(Duration::from_secs(secs))
    }
}

fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400)) => {
            29
        }
        2 => 28,
        _ => 0,
    }
}

// Inverse of media_tools' civil_from_days, used only for filename stamps.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let mp = i64::from(month) + if month > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Split a screenshot's file stem into its media name and optional UTC stamp.
/// Accepts `name-YYYYMMDDTHHMMSS` and the `-1`, `-2`, … suffix used by
/// [`crate::media_tools::save_frame`] when a name is already taken.
pub fn parse_screenshot_name(stem: &str) -> (String, Option<Stamp>) {
    fn trailing_stamp(text: &str) -> Option<(&str, Stamp)> {
        let (head, tail) = text.rsplit_once('-')?;
        let stamp = Stamp::from_compact(tail)?;
        Some((head, stamp))
    }
    let without_collision = stem.rsplit_once('-').and_then(|(head, tail)| {
        if !tail.is_empty() && tail.bytes().all(|byte| byte.is_ascii_digit()) {
            Some(head)
        } else {
            None
        }
    });
    if let Some((head, stamp)) = without_collision
        .and_then(trailing_stamp)
        .or_else(|| trailing_stamp(stem))
    {
        let media = head.trim_end_matches('_');
        return (
            if media.is_empty() {
                "screenshot".to_owned()
            } else {
                media.to_owned()
            },
            Some(stamp),
        );
    }
    (
        if stem.is_empty() {
            "screenshot".to_owned()
        } else {
            stem.to_owned()
        },
        None,
    )
}

/// One scanned image. `captured_at` prefers the filename stamp and falls back
/// to the modification time; dimensions are `None` when the header is missing,
/// truncated or unrecognized (the file itself is never decoded).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Screenshot {
    pub path: PathBuf,
    pub media_name: String,
    pub stamp: Option<Stamp>,
    pub captured_at: SystemTime,
    pub size: u64,
    pub modified: SystemTime,
    pub dimensions: Option<(u32, u32)>,
}

impl Screenshot {
    fn from_file(path: PathBuf, metadata: &fs::Metadata, limits: ScanLimits) -> Self {
        let stem = path
            .file_stem()
            .and_then(OsStr::to_str)
            .unwrap_or("screenshot");
        let (media_name, stamp) = parse_screenshot_name(stem);
        let modified = metadata.modified().unwrap_or(UNIX_EPOCH);
        let captured_at = stamp.and_then(Stamp::to_time).unwrap_or(modified);
        let dimensions = read_dimensions(&path, limits.max_header_bytes);
        Self {
            path,
            media_name,
            stamp,
            captured_at,
            size: metadata.len(),
            modified,
            dimensions,
        }
    }
}

/// Read just enough bytes to ask the image crate for header dimensions. No
/// pixel data is decoded, so cost is bounded by `max_header_bytes`.
fn read_dimensions(path: &Path, max_header_bytes: u64) -> Option<(u32, u32)> {
    let mut bytes = Vec::new();
    let file = File::open(path).ok()?;
    file.take(max_header_bytes).read_to_end(&mut bytes).ok()?;
    let mut reader = ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_DIMENSION);
    limits.max_image_height = Some(MAX_DIMENSION);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let decoder = reader.into_decoder().ok()?;
    let (width, height) = decoder.dimensions();
    (width > 0 && height > 0 && width <= MAX_DIMENSION && height <= MAX_DIMENSION)
        .then_some((width, height))
}

/// Case-insensitive identity used to drop aliases of the same file.
fn identity(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/").to_lowercase()
}

/// Drop repeated paths (including case-only aliases on Windows).
pub fn dedupe_screenshots(items: Vec<Screenshot>) -> Vec<Screenshot> {
    let mut seen = HashSet::new();
    items
        .into_iter()
        .filter(|shot| seen.insert(identity(&shot.path)))
        .collect()
}

fn is_image_name(name: &OsStr) -> bool {
    matches!(
        Path::new(name)
            .extension()
            .and_then(OsStr::to_str)
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str(),
        "png" | "jpg" | "jpeg" | "jpe" | "webp"
    )
}

fn skip_entry(name: &OsStr, path: &Path) -> bool {
    if name.to_str().is_some_and(|name| name.starts_with('.')) {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;

        const ATTRIBUTES: u32 = 0x2 | 0x4 | 0x400; // hidden | system | reparse point
        fs::symlink_metadata(path).is_ok_and(|meta| meta.file_attributes() & ATTRIBUTES != 0)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

fn inside_root(root: &Path, path: &Path) -> bool {
    path.strip_prefix(root).is_ok_and(|relative| {
        relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    })
}

fn validate_root(root: &Path) -> Result<PathBuf, GalleryError> {
    if root.as_os_str().is_empty()
        || root
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(GalleryError::InvalidRoot);
    }
    let root = std::path::absolute(root).map_err(|_| GalleryError::InvalidRoot)?;
    if !fs::metadata(&root)
        .map_err(|error| map_io(&error))?
        .is_dir()
    {
        return Err(GalleryError::InvalidRoot);
    }
    Ok(root)
}

/// Scan a screenshot directory. Links, hidden/system entries and reparse
/// points are skipped so recursion cannot escape `root`.
pub fn scan(root: &Path, limits: ScanLimits) -> Result<Vec<Screenshot>, GalleryError> {
    let root = validate_root(root)?;
    let mut pending = vec![(root, 0usize)];
    let mut found = Vec::new();
    let mut visited = 0usize;
    while let Some((directory, depth)) = pending.pop() {
        for entry in fs::read_dir(&directory).map_err(|error| map_io(&error))? {
            let entry = entry.map_err(|error| map_io(&error))?;
            visited += 1;
            if visited > limits.max_entries {
                return Err(GalleryError::TooManyEntries {
                    max: limits.max_entries,
                });
            }
            let name = entry.file_name();
            let path = entry.path();
            let kind = entry.file_type().map_err(|error| map_io(&error))?;
            if kind.is_symlink() || skip_entry(&name, &path) {
                continue;
            }
            if kind.is_dir() {
                if limits.recursive {
                    if depth + 1 > limits.max_depth {
                        return Err(GalleryError::Depth {
                            max: limits.max_depth,
                        });
                    }
                    pending.push((path, depth + 1));
                }
                continue;
            }
            if !kind.is_file() || !is_image_name(&name) {
                continue;
            }
            let metadata = entry.metadata().map_err(|error| map_io(&error))?;
            found.push(Screenshot::from_file(path, &metadata, limits));
        }
    }
    found.sort_by(|left, right| {
        right
            .captured_at
            .cmp(&left.captured_at)
            .then_with(|| left.path.cmp(&right.path))
    });
    Ok(dedupe_screenshots(found))
}

/// Case-insensitive substring filters; date bounds are inclusive.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GalleryFilter {
    pub media: Option<String>,
    pub from: Option<GalleryDate>,
    pub to: Option<GalleryDate>,
    pub search: Option<String>,
}

impl GalleryFilter {
    pub fn matches(&self, shot: &Screenshot) -> bool {
        let contains =
            |haystack: &str, needle: &str| haystack.to_lowercase().contains(&needle.to_lowercase());
        if let Some(media) = &self.media {
            if !contains(&shot.media_name, media) {
                return false;
            }
        }
        let date = GalleryDate::from_time(shot.captured_at);
        if self.from.is_some_and(|from| date < from) || self.to.is_some_and(|to| date > to) {
            return false;
        }
        if let Some(search) = &self.search {
            let file_name = shot.path.file_name().and_then(OsStr::to_str).unwrap_or("");
            if !contains(file_name, search) && !contains(&shot.media_name, search) {
                return false;
            }
        }
        true
    }
}

/// Consecutive entries of one date in the current (filtered) view.
#[derive(Debug, Clone, PartialEq)]
pub struct DateGroup<'a> {
    pub date: GalleryDate,
    pub screenshots: Vec<&'a Screenshot>,
}

/// Keyboard movement over the filtered view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavKey {
    Previous,
    Next,
    Home,
    End,
    PageUp,
    PageDown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenPlan {
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevealPlan {
    pub path: PathBuf,
}

/// One file move. Executors must use a single same-volume, no-replace rename;
/// never copy-then-delete, which could lose the file halfway through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashMove {
    pub from: PathBuf,
    pub to: PathBuf,
}

/// Explicit, non-destructive delete request. Nothing is removed by building
/// this plan: the executor moves each file atomically into `trash`, stopping
/// on the first failure, and leaves the files restorable by moving them back.
/// `trash` lives under the gallery root so renames stay on the same volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeletePlan {
    pub trash: PathBuf,
    pub moves: Vec<TrashMove>,
}

impl DeletePlan {
    pub fn is_empty(&self) -> bool {
        self.moves.is_empty()
    }
}

/// Executors must use a no-replace atomic rename and re-plan on a collision;
/// the destination chosen here may be taken between planning and execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenamePlan {
    pub from: PathBuf,
    pub to: PathBuf,
}

/// One browsing session. Selection indices address the filtered, bounded view;
/// all plan paths are checked against the gallery root.
#[derive(Debug, Clone)]
pub struct Gallery {
    root: PathBuf,
    trash: PathBuf,
    limits: ScanLimits,
    page_size: usize,
    screenshots: Vec<Screenshot>,
    visible: Vec<usize>,
    filter: GalleryFilter,
    cursor: Option<usize>,
    anchor: Option<usize>,
    selected: BTreeSet<usize>,
    truncated: bool,
    error: Option<GalleryError>,
}

impl Gallery {
    pub fn open(root: &Path) -> Result<Self, GalleryError> {
        Self::with_limits(root, ScanLimits::default())
    }

    pub fn with_limits(root: &Path, limits: ScanLimits) -> Result<Self, GalleryError> {
        let root = validate_root(root)?;
        let screenshots = scan(&root, limits)?;
        let trash = root.join(TRASH_DIR);
        let mut gallery = Self {
            root,
            trash,
            limits,
            page_size: DEFAULT_PAGE_SIZE,
            screenshots,
            visible: Vec::new(),
            filter: GalleryFilter::default(),
            cursor: None,
            anchor: None,
            selected: BTreeSet::new(),
            truncated: false,
            error: None,
        };
        gallery.rebuild_view();
        Ok(gallery)
    }

    /// Override the trash directory; it must still be inside the gallery root.
    pub fn with_trash_dir(mut self, trash: &Path) -> Result<Self, GalleryError> {
        if !inside_root(&self.root, trash) {
            return Err(GalleryError::OutsideRoot);
        }
        self.trash = std::path::absolute(trash).map_err(|_| GalleryError::InvalidRoot)?;
        Ok(self)
    }

    pub fn with_page_size(mut self, page_size: usize) -> Self {
        self.page_size = page_size.max(1);
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn trash_dir(&self) -> &Path {
        &self.trash
    }

    pub fn error(&self) -> Option<&GalleryError> {
        self.error.as_ref()
    }

    pub fn clear_error(&mut self) {
        self.error = None;
    }

    /// Re-scan. On failure the previous view stays usable and `error` is set.
    pub fn refresh(&mut self) -> Result<(), GalleryError> {
        match scan(&self.root, self.limits) {
            Ok(screenshots) => {
                self.screenshots = screenshots;
                self.error = None;
                self.rebuild_view();
                Ok(())
            }
            Err(error) => {
                self.error = Some(error.clone());
                Err(error)
            }
        }
    }

    pub fn screenshots(&self) -> &[Screenshot] {
        &self.screenshots
    }

    pub fn filter(&self) -> &GalleryFilter {
        &self.filter
    }

    pub fn truncated(&self) -> bool {
        self.truncated
    }

    pub fn set_filter(&mut self, filter: GalleryFilter) {
        self.filter = filter;
        self.rebuild_view();
    }

    fn rebuild_view(&mut self) {
        let mut visible: Vec<usize> = self
            .screenshots
            .iter()
            .enumerate()
            .filter(|(_, shot)| self.filter.matches(shot))
            .take(self.limits.max_results.saturating_add(1))
            .map(|(index, _)| index)
            .collect();
        self.truncated = visible.len() > self.limits.max_results;
        visible.truncate(self.limits.max_results);
        self.visible = visible;
        self.cursor = None;
        self.anchor = None;
        self.selected.clear();
        if !self.visible.is_empty() {
            self.select(0);
        }
    }

    /// Current filtered view, newest first and capped by `max_results`.
    pub fn visible(&self) -> Vec<&Screenshot> {
        self.visible
            .iter()
            .map(|index| &self.screenshots[*index])
            .collect()
    }

    pub fn groups(&self) -> Vec<DateGroup<'_>> {
        let mut groups: Vec<DateGroup<'_>> = Vec::new();
        for index in &self.visible {
            let shot = &self.screenshots[*index];
            let date = GalleryDate::from_time(shot.captured_at);
            match groups.last_mut() {
                Some(group) if group.date == date => group.screenshots.push(shot),
                _ => groups.push(DateGroup {
                    date,
                    screenshots: vec![shot],
                }),
            }
        }
        groups
    }

    pub fn current(&self) -> Option<usize> {
        self.cursor
    }

    pub fn anchor(&self) -> Option<usize> {
        self.anchor
    }

    pub fn selected_indices(&self) -> &BTreeSet<usize> {
        &self.selected
    }

    pub fn current_screenshot(&self) -> Option<&Screenshot> {
        self.cursor
            .map(|index| &self.screenshots[self.visible[index]])
    }

    pub fn selected_screenshots(&self) -> Vec<&Screenshot> {
        self.selected
            .iter()
            .map(|index| &self.screenshots[self.visible[*index]])
            .collect()
    }

    pub fn select(&mut self, index: usize) {
        self.move_to(index, false);
    }

    /// Move the cursor, keeping the anchor to extend a range selection.
    pub fn navigate(&mut self, key: NavKey, extend: bool) {
        let len = self.visible.len();
        if len == 0 {
            return;
        }
        let current = self.cursor.unwrap_or(0);
        let target = match key {
            NavKey::Previous => current.saturating_sub(1),
            NavKey::Next => current.saturating_add(1).min(len - 1),
            NavKey::Home => 0,
            NavKey::End => len - 1,
            NavKey::PageUp => current.saturating_sub(self.page_size),
            NavKey::PageDown => current.saturating_add(self.page_size).min(len - 1),
        };
        self.move_to(target, extend);
    }

    fn move_to(&mut self, index: usize, extend: bool) {
        if index >= self.visible.len() {
            return;
        }
        let anchor = if extend {
            self.anchor.unwrap_or(self.cursor.unwrap_or(index))
        } else {
            index
        };
        self.cursor = Some(index);
        self.anchor = Some(anchor);
        self.selected = if extend {
            (anchor.min(index)..=anchor.max(index)).collect()
        } else {
            BTreeSet::from([index])
        };
    }

    /// Ctrl-click style toggle; the toggled index becomes the new anchor.
    pub fn toggle(&mut self, index: usize) {
        if index >= self.visible.len() {
            return;
        }
        self.cursor = Some(index);
        self.anchor = Some(index);
        if !self.selected.remove(&index) {
            self.selected.insert(index);
        }
    }

    pub fn select_all(&mut self) {
        self.anchor = Some(0);
        self.selected = (0..self.visible.len()).collect();
        self.cursor = self.selected.range(..).next_back().copied();
    }

    pub fn clear_selection(&mut self) {
        self.cursor = None;
        self.anchor = None;
        self.selected.clear();
    }

    fn checked_file(&self, path: &Path) -> Result<PathBuf, GalleryError> {
        if !inside_root(&self.root, path) {
            return Err(GalleryError::OutsideRoot);
        }
        let full = std::path::absolute(path).map_err(|_| GalleryError::OutsideRoot)?;
        if !inside_root(&self.root, &full) || !self.screenshots.iter().any(|shot| shot.path == full)
        {
            return Err(GalleryError::UnknownScreenshot);
        }
        let metadata = match fs::symlink_metadata(&full) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(GalleryError::MissingFile)
            }
            Err(error) => return Err(map_io(&error)),
        };
        if !metadata.is_file() {
            return Err(GalleryError::MissingFile);
        }
        Ok(full)
    }

    fn free_path(&self, directory: &Path, file_name: &str) -> Result<PathBuf, GalleryError> {
        let path = Path::new(file_name);
        let stem = path
            .file_stem()
            .and_then(OsStr::to_str)
            .unwrap_or(file_name);
        let extension = path.extension().and_then(OsStr::to_str).unwrap_or("");
        for attempt in 0..MAX_COLLISIONS {
            let name = if attempt == 0 {
                file_name.to_owned()
            } else if extension.is_empty() {
                format!("{stem}-{attempt}")
            } else {
                format!("{stem}-{attempt}.{extension}")
            };
            let candidate = directory.join(name);
            match fs::symlink_metadata(&candidate) {
                Ok(_) => continue,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(candidate),
                Err(error) => return Err(map_io(&error)),
            }
        }
        Err(GalleryError::Collision)
    }

    pub fn open_plan_for(&self, path: &Path) -> Result<OpenPlan, GalleryError> {
        self.checked_file(path).map(|path| OpenPlan { path })
    }

    pub fn reveal_plan_for(&self, path: &Path) -> Result<RevealPlan, GalleryError> {
        self.checked_file(path).map(|path| RevealPlan { path })
    }

    pub fn open_plan(&self) -> Option<OpenPlan> {
        self.current_screenshot()
            .and_then(|shot| self.open_plan_for(&shot.path).ok())
    }

    pub fn reveal_plan(&self) -> Option<RevealPlan> {
        self.current_screenshot()
            .and_then(|shot| self.reveal_plan_for(&shot.path).ok())
    }

    /// Build a trash plan for explicit paths. `confirm` must be true; a false
    /// value is an error so an accidental call can never produce a delete plan.
    pub fn delete_plan_for(
        &self,
        paths: &[PathBuf],
        confirm: bool,
    ) -> Result<DeletePlan, GalleryError> {
        if !confirm {
            return Err(GalleryError::NotConfirmed);
        }
        if paths.is_empty() {
            return Err(GalleryError::NotSelected);
        }
        let mut moves = Vec::new();
        let mut seen = HashSet::new();
        for path in paths {
            let from = self.checked_file(path)?;
            if !seen.insert(identity(&from)) {
                continue;
            }
            let name = from
                .file_name()
                .and_then(OsStr::to_str)
                .ok_or(GalleryError::OutsideRoot)?;
            let to = self.free_path(&self.trash, name)?;
            moves.push(TrashMove { from, to });
        }
        Ok(DeletePlan {
            trash: self.trash.clone(),
            moves,
        })
    }

    pub fn delete_plan(&self, confirm: bool) -> Result<DeletePlan, GalleryError> {
        let paths: Vec<PathBuf> = self
            .selected_screenshots()
            .into_iter()
            .map(|shot| shot.path.clone())
            .collect();
        self.delete_plan_for(&paths, confirm)
    }

    /// Plan a same-directory rename without overwriting an existing file.
    pub fn rename_plan_for(&self, path: &Path, new_stem: &str) -> Result<RenamePlan, GalleryError> {
        let from = self.checked_file(path)?;
        let stem = valid_stem(new_stem)?;
        let extension = from.extension().and_then(OsStr::to_str).unwrap_or("");
        let name = if extension.is_empty() {
            stem
        } else {
            format!("{stem}.{extension}")
        };
        let parent = from.parent().ok_or(GalleryError::OutsideRoot)?;
        let to = self.free_path(parent, &name)?;
        if to == from {
            return Err(GalleryError::Collision);
        }
        Ok(RenamePlan { from, to })
    }

    pub fn rename_plan(&self, new_stem: &str) -> Result<RenamePlan, GalleryError> {
        if self.selected.len() != 1 {
            return Err(GalleryError::NotSelected);
        }
        let shot = self.selected_screenshots()[0];
        self.rename_plan_for(&shot.path, new_stem)
    }
}

fn valid_stem(input: &str) -> Result<String, GalleryError> {
    let stem = input.trim();
    if stem.is_empty()
        || stem.len() > MAX_NAME_LEN
        || stem == "."
        || stem == ".."
        || stem.ends_with(['.', ' '])
        || stem.chars().any(|ch| {
            matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || ch.is_control()
        })
    {
        return Err(GalleryError::InvalidName);
    }
    let upper = stem.to_ascii_uppercase();
    let base = upper.split('.').next().unwrap_or("");
    let reserved = base == "CON"
        || base == "PRN"
        || base == "AUX"
        || base == "NUL"
        || (base.len() == 4
            && (base.starts_with("COM") || base.starts_with("LPT"))
            && base.as_bytes()[3].is_ascii_digit()
            && base.as_bytes()[3] != b'0');
    if reserved {
        return Err(GalleryError::InvalidName);
    }
    Ok(stem.to_owned())
}

/// Move planned screenshots into their trash directory without replacing a
/// file that appeared between planning and execution.
pub fn execute_delete(plan: &DeletePlan) -> Result<(), String> {
    std::fs::create_dir_all(&plan.trash)
        .map_err(|error| format!("Could not create screenshot trash: {error}"))?;
    for move_plan in &plan.moves {
        if move_plan.to.exists() {
            return Err("A file with that name is already in the trash".into());
        }
        std::fs::rename(&move_plan.from, &move_plan.to)
            .map_err(|error| format!("Could not move screenshot to trash: {error}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::jpeg::JpegEncoder;
    use image::{ColorType, ImageEncoder, RgbImage};
    use std::io::Cursor;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "nova-gallery-test-{label}-{}-{id}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write(path: &Path, bytes: &[u8]) {
        fs::write(path, bytes).unwrap();
    }

    fn png_bytes(width: u32, height: u32) -> Vec<u8> {
        let image = RgbImage::from_pixel(width, height, image::Rgb([10, 20, 30]));
        let mut out = Cursor::new(Vec::new());
        image::codecs::png::PngEncoder::new(&mut out)
            .write_image(image.as_raw(), width, height, ColorType::Rgb8.into())
            .unwrap();
        out.into_inner()
    }

    fn jpeg_bytes(width: u32, height: u32) -> Vec<u8> {
        let image = RgbImage::from_pixel(width, height, image::Rgb([10, 20, 30]));
        let mut out = Cursor::new(Vec::new());
        JpegEncoder::new_with_quality(&mut out, 90)
            .write_image(image.as_raw(), width, height, ColorType::Rgb8.into())
            .unwrap();
        out.into_inner()
    }

    // Minimal RIFF/WEBP/VP8L header: dimensions are packed in a little-endian u32.
    fn webp_bytes(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = b"RIFF\0\0\0\0WEBPVP8L\x05\0\0\0\x2f".to_vec();
        bytes.extend_from_slice(&((width - 1) | ((height - 1) << 14)).to_le_bytes());
        bytes
    }

    fn name(media: &str, stamp: &str, extension: &str) -> String {
        format!("{media}-{stamp}.{extension}")
    }

    #[test]
    fn scan_parses_names_formats_and_headers() {
        let temp = TempDir::new("scan");
        write(
            &temp.0.join(name("Movie_2024", "20260130T123456", "PNG")),
            &png_bytes(12, 8),
        );
        write(
            &temp.0.join(name("show", "20260201T010203", "jpg")),
            &jpeg_bytes(16, 9),
        );
        write(
            &temp.0.join(name("clip", "20260202T010203", "webp")),
            &webp_bytes(32, 18),
        );
        write(&temp.0.join("notes.txt"), b"ignore me");

        let shots = scan(&temp.0, ScanLimits::default()).unwrap();
        assert_eq!(shots.len(), 3);
        let clip = shots.iter().find(|shot| shot.media_name == "clip").unwrap();
        assert_eq!(clip.dimensions, Some((32, 18)));
        assert_eq!(clip.stamp.unwrap().date.day, 2);
        let movie = shots
            .iter()
            .find(|shot| shot.media_name == "Movie_2024")
            .unwrap();
        assert_eq!(movie.dimensions, Some((12, 8)));
        assert_eq!(movie.size, fs::metadata(&movie.path).unwrap().len());
        assert_eq!(
            movie.modified,
            fs::metadata(&movie.path).unwrap().modified().unwrap()
        );
        assert!(shots.iter().all(|shot| shot
            .path
            .extension()
            .unwrap()
            .to_str()
            .unwrap()
            .to_lowercase()
            != "txt"));
    }

    #[test]
    fn parses_collision_suffix_and_rejects_bad_stamps() {
        let (media, stamp) = parse_screenshot_name("Movie_2024-20260130T123456-2");
        assert_eq!(media, "Movie_2024");
        assert_eq!(stamp.unwrap().second, 56);
        let (media, stamp) = parse_screenshot_name("plain-name");
        assert_eq!(media, "plain-name");
        assert_eq!(stamp, None);
        let (_, stamp) = parse_screenshot_name("x-20261340T123456");
        assert_eq!(stamp, None);
    }

    #[test]
    fn sorts_newest_first_and_groups_by_date() {
        let temp = TempDir::new("sort");
        for (media, stamp) in [
            ("old", "20260101T000000"),
            ("new", "20260305T235959"),
            ("mid", "20260305T010000"),
        ] {
            write(&temp.0.join(name(media, stamp, "png")), &png_bytes(2, 2));
        }
        let gallery = Gallery::open(&temp.0).unwrap();
        let visible = gallery.visible();
        let media: Vec<_> = visible
            .iter()
            .map(|shot| shot.media_name.as_str())
            .collect();
        assert_eq!(media, ["new", "mid", "old"]);
        let groups = gallery.groups();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].date.to_string(), "2026-03-05");
        assert_eq!(groups[0].screenshots.len(), 2);
        assert_eq!(groups[1].date.to_string(), "2026-01-01");
    }

    #[test]
    fn filters_by_media_range_and_search() {
        let temp = TempDir::new("filter");
        for (media, stamp) in [
            ("movie-one", "20260101T120000"),
            ("movie-two", "20260301T120000"),
            (" clip ", "20260401T120000"),
        ] {
            write(&temp.0.join(name(media, stamp, "png")), &png_bytes(1, 1));
        }
        let mut gallery = Gallery::open(&temp.0).unwrap();
        gallery.set_filter(GalleryFilter {
            media: Some("MOVIE".into()),
            from: Some(GalleryDate {
                year: 2026,
                month: 2,
                day: 1,
            }),
            ..GalleryFilter::default()
        });
        assert_eq!(gallery.visible().len(), 1);
        assert_eq!(gallery.visible()[0].media_name, "movie-two");

        gallery.set_filter(GalleryFilter {
            to: Some(GalleryDate {
                year: 2026,
                month: 2,
                day: 1,
            }),
            search: Some("ONE".into()),
            ..GalleryFilter::default()
        });
        assert_eq!(gallery.visible().len(), 1);
        assert_eq!(gallery.visible()[0].media_name, "movie-one");
    }

    #[test]
    fn dedupe_drops_case_aliases() {
        let temp = TempDir::new("dedupe");
        let path = temp.0.join(name("movie", "20260101T120000", "png"));
        write(&path, &png_bytes(1, 1));
        let first = scan(&temp.0, ScanLimits::default()).unwrap();
        let mut duplicate = first[0].clone();
        let aliased =
            path.with_file_name(path.file_name().unwrap().to_string_lossy().to_uppercase());
        duplicate.path = aliased;
        let result = dedupe_screenshots(vec![first[0].clone(), duplicate, first[0].clone()]);
        assert_eq!(result.len(), 1);
    }

    #[test]
    fn plans_refuse_paths_outside_the_root() {
        let temp = TempDir::new("outside");
        let outside = TempDir::new("outside-target");
        let path = temp.0.join(name("movie", "20260101T120000", "png"));
        write(&path, &png_bytes(1, 1));
        let escape = temp.0.join("..").join(outside.0.file_name().unwrap());
        let gallery = Gallery::open(&temp.0).unwrap();

        assert_eq!(
            gallery.open_plan_for(&escape),
            Err(GalleryError::OutsideRoot)
        );
        assert_eq!(
            gallery.reveal_plan_for(&escape),
            Err(GalleryError::OutsideRoot)
        );
        assert_eq!(
            gallery.rename_plan_for(&escape, "new"),
            Err(GalleryError::OutsideRoot)
        );
        assert_eq!(
            gallery.delete_plan_for(&[escape], true),
            Err(GalleryError::OutsideRoot)
        );
        assert_eq!(
            gallery.delete_plan_for(&[outside.0.join("x.png")], true),
            Err(GalleryError::OutsideRoot)
        );
        assert!(gallery.with_trash_dir(&outside.0).is_err());
    }

    #[test]
    fn delete_plan_is_explicit_and_never_executes() {
        let temp = TempDir::new("delete");
        let first = temp.0.join(name("a", "20260101T120000", "png"));
        let second = temp.0.join(name("b", "20260102T120000", "png"));
        write(&first, &png_bytes(1, 1));
        write(&second, &png_bytes(1, 1));
        let mut gallery = Gallery::open(&temp.0).unwrap();
        gallery.select_all();

        assert_eq!(gallery.delete_plan(false), Err(GalleryError::NotConfirmed));
        let plan = gallery.delete_plan(true).unwrap();
        assert_eq!(plan.moves.len(), 2);
        assert_eq!(plan.trash, temp.0.join(TRASH_DIR));
        assert!(plan
            .moves
            .iter()
            .all(|move_| { move_.from.starts_with(&temp.0) && move_.to.starts_with(&plan.trash) }));
        assert!(plan.moves.iter().all(|move_| move_.from.exists()));
        assert!(!plan.trash.exists());
        assert_eq!(
            gallery.delete_plan_for(&[], true),
            Err(GalleryError::NotSelected)
        );
    }

    #[test]
    fn rename_plan_avoids_collisions_and_validates_names() {
        let temp = TempDir::new("rename");
        let first = temp.0.join(name("a", "20260101T120000", "png"));
        let taken = temp.0.join("New.png");
        write(&first, &png_bytes(1, 1));
        write(&taken, &png_bytes(1, 1));
        let mut gallery = Gallery::open(&temp.0).unwrap();
        gallery.set_filter(GalleryFilter {
            media: Some("a".into()),
            ..GalleryFilter::default()
        });
        let plan = gallery.rename_plan("New").unwrap();
        assert_eq!(plan.from, first);
        assert_eq!(plan.to, temp.0.join("New-1.png"));
        assert!(!plan.to.exists());

        fs::remove_file(&taken).unwrap();
        let plan = gallery.rename_plan("New").unwrap();
        assert_eq!(plan.to, taken);
        assert_eq!(
            gallery.rename_plan("New/../x"),
            Err(GalleryError::InvalidName)
        );
        assert_eq!(gallery.rename_plan("CON"), Err(GalleryError::InvalidName));
    }

    #[test]
    fn empty_directory_has_no_entries_or_plans() {
        let temp = TempDir::new("empty");
        let mut gallery = Gallery::open(&temp.0).unwrap();
        assert!(gallery.visible().is_empty());
        assert!(gallery.groups().is_empty());
        assert_eq!(gallery.open_plan(), None);
        assert_eq!(gallery.reveal_plan(), None);
        assert_eq!(gallery.delete_plan(true), Err(GalleryError::NotSelected));
        gallery.navigate(NavKey::Next, false);
        gallery.navigate(NavKey::End, true);
        assert_eq!(gallery.current(), None);
        assert!(gallery.selected_indices().is_empty());
    }

    #[test]
    fn bounds_report_errors_and_truncate_queries() {
        let temp = TempDir::new("bounds");
        for day in 1..=3 {
            write(
                &temp
                    .0
                    .join(name("movie", &format!("2026010{day}T120000"), "png")),
                &png_bytes(1, 1),
            );
        }
        let limits = ScanLimits {
            max_entries: 2,
            ..ScanLimits::default()
        };
        assert_eq!(
            scan(&temp.0, limits),
            Err(GalleryError::TooManyEntries { max: 2 })
        );

        let nested = temp.0.join("nested");
        fs::create_dir_all(nested.join("deep")).unwrap();
        write(
            &nested
                .join("deep")
                .join(name("movie", "20260101T120000", "png")),
            &png_bytes(1, 1),
        );
        let limits = ScanLimits {
            recursive: true,
            max_depth: 1,
            ..ScanLimits::default()
        };
        assert_eq!(scan(&temp.0, limits), Err(GalleryError::Depth { max: 1 }));

        let limits = ScanLimits {
            max_results: 1,
            ..ScanLimits::default()
        };
        let gallery = Gallery::with_limits(&temp.0, limits).unwrap();
        assert_eq!(gallery.visible().len(), 1);
        assert!(gallery.truncated());
    }

    #[test]
    fn selection_and_keyboard_navigation_track_ranges() {
        let temp = TempDir::new("selection");
        for day in 1..=6 {
            write(
                &temp
                    .0
                    .join(name("movie", &format!("2026010{day}T120000"), "png")),
                &png_bytes(1, 1),
            );
        }
        let mut gallery = Gallery::open(&temp.0).unwrap().with_page_size(2);
        assert_eq!(gallery.current(), Some(0));
        gallery.navigate(NavKey::Next, false);
        assert_eq!(gallery.current(), Some(1));
        assert_eq!(gallery.selected_indices().len(), 1);
        gallery.navigate(NavKey::PageDown, true);
        assert_eq!(gallery.current(), Some(3));
        assert_eq!(gallery.anchor(), Some(1));
        assert_eq!(gallery.selected_indices().len(), 3);
        assert_eq!(gallery.selected_screenshots().len(), 3);
        gallery.navigate(NavKey::End, false);
        assert_eq!(gallery.current(), Some(5));
        gallery.navigate(NavKey::Next, false);
        assert_eq!(gallery.current(), Some(5));
        gallery.navigate(NavKey::Home, true);
        assert_eq!(gallery.selected_indices().len(), 6);
        gallery.toggle(2);
        assert_eq!(gallery.anchor(), Some(2));
        assert!(!gallery.selected_indices().contains(&2));
        gallery.clear_selection();
        assert!(gallery.selected_screenshots().is_empty());
    }

    #[test]
    fn missing_directory_file_and_header_bounds_are_safe() {
        let temp = TempDir::new("missing");
        let absent = temp.0.join("absent");
        assert_eq!(Gallery::open(&absent).err(), Some(GalleryError::NotFound));

        let file = temp.0.join("not-a-dir.png");
        write(&file, &png_bytes(1, 1));
        assert_eq!(Gallery::open(&file).err(), Some(GalleryError::InvalidRoot));

        let stored = temp.0.join(name("movie", "20260101T120000", "png"));
        write(&stored, &png_bytes(1, 1));
        let gallery = Gallery::open(&temp.0).unwrap();
        fs::remove_file(&stored).unwrap();
        assert_eq!(
            gallery.open_plan_for(&stored),
            Err(GalleryError::MissingFile)
        );

        let limits = ScanLimits {
            max_header_bytes: 4,
            ..ScanLimits::default()
        };
        assert!(scan(&temp.0, limits).unwrap()[0].dimensions.is_none());
    }

    #[test]
    fn root_with_traversal_is_rejected() {
        let temp = TempDir::new("root-traversal");
        let escaped = temp.0.join("..");
        assert_eq!(
            Gallery::open(&escaped).err(),
            Some(GalleryError::InvalidRoot)
        );
    }
}

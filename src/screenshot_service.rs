//! UI-free screenshot service over the engine's decoded RGBA frames.
//!
//! A capture carries an engine frame, the media path, the playback position and
//! an optional filename stamp. The service resolves the screenshot directory
//! from settings (falling back to Pictures), saves through
//! [`crate::media_tools::save_frame`], and returns the resulting
//! [`screenshot_gallery::Screenshot`]. Identical frame + media + position
//! requests are deduplicated in memory, so holding a key down cannot fill the
//! directory with byte-for-byte copies. Gallery browsing and cleanup only
//! produce plans; nothing here opens, moves or deletes a file.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use crate::media_tools::{self, utc_timestamp, FramePixels, MediaToolsError};
use crate::screenshot_gallery::{
    self, DeletePlan, Gallery, GalleryError, GalleryFilter, OpenPlan, RevealPlan, ScanLimits,
    Screenshot,
};
use crate::settings::Settings;

const DEFAULT_MAX_FRAME_BYTES: u64 = 64 * 1024 * 1024;
const DEFAULT_MAX_DEDUPE_ENTRIES: usize = 256;
const DEFAULT_MAX_SCREENSHOTS: usize = 500;
const DEFAULT_MAX_AGE: Duration = Duration::from_secs(90 * 24 * 3600);

/// Failures that callers can show without knowing about the gallery or encoder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScreenshotServiceError {
    Directory(String),
    Frame(MediaToolsError),
    Gallery(GalleryError),
}

impl fmt::Display for ScreenshotServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Directory(message) => f.write_str(message),
            Self::Frame(error) => error.fmt(f),
            Self::Gallery(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for ScreenshotServiceError {}

impl From<MediaToolsError> for ScreenshotServiceError {
    fn from(error: MediaToolsError) -> Self {
        Self::Frame(error)
    }
}

impl From<GalleryError> for ScreenshotServiceError {
    fn from(error: GalleryError) -> Self {
        Self::Gallery(error)
    }
}

/// Bounds for captures, the in-memory dedupe window and gallery scans.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServiceLimits {
    pub max_frame_bytes: u64,
    pub max_dedupe_entries: usize,
    pub scan: ScanLimits,
}

impl Default for ServiceLimits {
    fn default() -> Self {
        Self {
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
            max_dedupe_entries: DEFAULT_MAX_DEDUPE_ENTRIES,
            scan: ScanLimits::default(),
        }
    }
}

/// Keep at most `max_count` newest screenshots and drop anything older than
/// `max_age`; either bound can be disabled with `None`. Cleanup is plan-only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CleanupPolicy {
    pub max_count: Option<usize>,
    pub max_age: Option<Duration>,
}

impl Default for CleanupPolicy {
    fn default() -> Self {
        Self {
            max_count: Some(DEFAULT_MAX_SCREENSHOTS),
            max_age: Some(DEFAULT_MAX_AGE),
        }
    }
}

/// One capture from the engine. `timestamp` is the playback position in
/// seconds (centisecond precision for dedupe); `stamp`, when supplied, is the
/// compact UTC stamp used in the filename instead of the current clock.
#[derive(Debug, Clone, Copy)]
pub struct CaptureRequest<'a> {
    pub frame: FramePixels<'a>,
    pub media: &'a Path,
    pub timestamp: f64,
    pub stamp: Option<&'a str>,
}

/// `saved` is false when the request matched a recent identical capture; the
/// screenshot is the already-existing gallery entry in that case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureResult {
    pub screenshot: Screenshot,
    pub saved: bool,
}

/// Resolve the configured directory, or `fallback` when none is configured.
pub fn resolve_screenshot_dir_with(
    settings: &Settings,
    fallback: Option<PathBuf>,
) -> Result<PathBuf, ScreenshotServiceError> {
    if let Some(dir) = settings
        .screenshot_dir
        .as_ref()
        .filter(|dir| !dir.as_os_str().is_empty())
    {
        return Ok(dir.clone());
    }
    fallback.ok_or_else(|| {
        ScreenshotServiceError::Directory(
            "no screenshot directory is configured and no fallback is available".to_owned(),
        )
    })
}

/// Windows fallback used elsewhere in Nova: `%USERPROFILE%\Pictures`.
pub fn resolve_screenshot_dir(settings: &Settings) -> Result<PathBuf, ScreenshotServiceError> {
    let fallback = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .map(|home| home.join("Pictures"));
    resolve_screenshot_dir_with(settings, fallback)
}

#[derive(Debug, Clone)]
pub struct ScreenshotService {
    dir: PathBuf,
    limits: ServiceLimits,
    policy: CleanupPolicy,
    seen: HashMap<Vec<u8>, PathBuf>,
    order: VecDeque<Vec<u8>>,
}

impl ScreenshotService {
    pub fn new(settings: &Settings) -> Result<Self, ScreenshotServiceError> {
        Ok(Self::new_with_dir(resolve_screenshot_dir(settings)?))
    }

    /// Explicit fallback injection, so callers and tests need no environment
    /// mutation when settings leave `screenshot_dir` unset.
    pub fn new_with_fallback(
        settings: &Settings,
        fallback: Option<PathBuf>,
    ) -> Result<Self, ScreenshotServiceError> {
        Ok(Self::new_with_dir(resolve_screenshot_dir_with(
            settings, fallback,
        )?))
    }

    pub fn new_with_dir(dir: PathBuf) -> Self {
        Self {
            dir,
            limits: ServiceLimits::default(),
            policy: CleanupPolicy::default(),
            seen: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    pub fn with_limits(mut self, limits: ServiceLimits) -> Self {
        self.limits = limits;
        self
    }

    pub fn with_policy(mut self, policy: CleanupPolicy) -> Self {
        self.policy = policy;
        self
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Validate, dedupe and save one frame, returning its gallery entry.
    pub fn capture(
        &mut self,
        request: CaptureRequest<'_>,
    ) -> Result<CaptureResult, ScreenshotServiceError> {
        checked_frame_len(request.frame, self.limits.max_frame_bytes)?;
        let key = dedupe_key(request);
        if let Some(path) = self.seen.get(&key).cloned() {
            if let Some(screenshot) = self.entry_for(&path)? {
                return Ok(CaptureResult {
                    screenshot,
                    saved: false,
                });
            }
            // The file was removed since capture: forget the stale key and save again.
            self.forget(&key);
        }

        let stamp = request
            .stamp
            .map(str::to_owned)
            .unwrap_or_else(utc_timestamp);
        let path = media_tools::save_frame(&self.dir, request.media, &stamp, request.frame)?;
        let screenshot = self
            .entry_for(&path)?
            .ok_or(ScreenshotServiceError::Gallery(GalleryError::MissingFile))?;
        self.remember(key, path);
        Ok(CaptureResult {
            screenshot,
            saved: true,
        })
    }

    pub fn gallery(&self) -> Result<Gallery, GalleryError> {
        Gallery::with_limits(&self.dir, self.limits.scan)
    }

    /// Newest-first, filtered gallery entries owned by the caller.
    pub fn list(&self, filter: &GalleryFilter) -> Result<Vec<Screenshot>, GalleryError> {
        let mut gallery = self.gallery()?;
        gallery.set_filter(filter.clone());
        Ok(gallery.visible().into_iter().cloned().collect())
    }

    pub fn open_plan_for(&self, path: &Path) -> Result<OpenPlan, GalleryError> {
        self.gallery()?.open_plan_for(path)
    }

    pub fn reveal_plan_for(&self, path: &Path) -> Result<RevealPlan, GalleryError> {
        self.gallery()?.reveal_plan_for(path)
    }

    pub fn delete_plan_for(
        &self,
        paths: &[PathBuf],
        confirm: bool,
    ) -> Result<DeletePlan, GalleryError> {
        self.gallery()?.delete_plan_for(paths, confirm)
    }

    /// Plan removal of expired and over-count screenshots. The plan is never
    /// executed here and is empty when nothing qualifies.
    pub fn cleanup_plan(&self, now: SystemTime) -> Result<DeletePlan, GalleryError> {
        let gallery = self.gallery()?;
        let mut paths = Vec::new();
        if let Some(max_age) = self.policy.max_age {
            let cutoff = now.checked_sub(max_age).unwrap_or(UNIX_EPOCH);
            for shot in gallery.screenshots() {
                if shot.captured_at < cutoff {
                    paths.push(shot.path.clone());
                }
            }
        }
        if let Some(max_count) = self.policy.max_count {
            for shot in gallery.screenshots().iter().skip(max_count) {
                if !paths.contains(&shot.path) {
                    paths.push(shot.path.clone());
                }
            }
        }
        if paths.is_empty() {
            return Ok(DeletePlan {
                trash: gallery.trash_dir().to_path_buf(),
                moves: Vec::new(),
            });
        }
        gallery.delete_plan_for(&paths, true)
    }

    fn entry_for(&self, path: &Path) -> Result<Option<Screenshot>, GalleryError> {
        let wanted = std::path::absolute(path).map_err(|_| GalleryError::OutsideRoot)?;
        Ok(screenshot_gallery::scan(&self.dir, self.limits.scan)?
            .into_iter()
            .find(|shot| shot.path == wanted))
    }

    fn remember(&mut self, key: Vec<u8>, path: PathBuf) {
        self.seen.insert(key.clone(), path);
        self.order.push_back(key);
        while self.order.len() > self.limits.max_dedupe_entries {
            if let Some(old) = self.order.pop_front() {
                self.seen.remove(&old);
            }
        }
    }

    fn forget(&mut self, key: &[u8]) {
        self.seen.remove(key);
        self.order.retain(|old| old.as_slice() != key);
    }
}

fn checked_frame_len(
    frame: FramePixels<'_>,
    max_bytes: u64,
) -> Result<usize, ScreenshotServiceError> {
    let (width, height) = (frame.width, frame.height);
    if width == 0 || height == 0 {
        return Err(MediaToolsError::InvalidGeometry(format!(
            "invalid screenshot dimensions {width}x{height}"
        ))
        .into());
    }
    let bytes = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| {
            MediaToolsError::InvalidGeometry(format!(
                "screenshot dimensions {width}x{height} overflow the RGBA frame size"
            ))
        })?;
    if bytes > max_bytes {
        return Err(MediaToolsError::InvalidGeometry(format!(
            "screenshot dimensions {width}x{height} need {bytes} bytes, above the {max_bytes}-byte limit"
        ))
        .into());
    }
    let expected = usize::try_from(bytes).map_err(|_| {
        MediaToolsError::InvalidGeometry(format!(
            "screenshot dimensions {width}x{height} exceed this platform's buffer limit"
        ))
    })?;
    if frame.data.len() != expected {
        return Err(MediaToolsError::BufferLength {
            width: frame.width,
            height: frame.height,
            expected,
            actual: frame.data.len(),
        }
        .into());
    }
    Ok(expected)
}

fn dedupe_key(request: CaptureRequest<'_>) -> Vec<u8> {
    let mut hash = Sha256::new();
    hash.update(b"nova-screenshot-capture-v1");
    let media = request.media.as_os_str().as_encoded_bytes();
    hash.update((media.len() as u64).to_le_bytes());
    hash.update(media);
    // Centiseconds smooth over trivial float jitter between identical frames.
    let position = if request.timestamp.is_finite() && request.timestamp >= 0.0 {
        (request.timestamp * 100.0).round() as i64
    } else {
        0
    };
    hash.update(position.to_le_bytes());
    hash.update([request.frame.format as u8]);
    hash.update(request.frame.width.to_le_bytes());
    hash.update(request.frame.height.to_le_bytes());
    hash.update(request.frame.data);
    hash.finalize().to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media_tools::PixelFormat;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            loop {
                let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir().join(format!(
                    "nova-screenshot-service-{label}-{}-{id}",
                    std::process::id()
                ));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("create temp directory: {e}"),
                }
            }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const STAMP: &str = "20261130T120000";

    fn capture<'a>(
        service: &mut ScreenshotService,
        media: &'a Path,
        stamp: &'a str,
        timestamp: f64,
        pixel: u8,
    ) -> CaptureResult {
        let data = [pixel, 0, 0, 255, 0, pixel, 0, 128];
        service
            .capture(CaptureRequest {
                frame: FramePixels {
                    width: 2,
                    height: 1,
                    data: &data,
                    format: PixelFormat::Rgba,
                },
                media,
                timestamp,
                stamp: Some(stamp),
            })
            .unwrap()
    }

    fn write_shot(dir: &Path, media: &str, stamp: &str, pixel: u8) -> PathBuf {
        let data = [pixel, 0, 0, 255];
        media_tools::save_frame(
            dir,
            Path::new(media),
            stamp,
            FramePixels {
                width: 1,
                height: 1,
                data: &data,
                format: PixelFormat::Rgba,
            },
        )
        .unwrap()
    }

    fn png_count(dir: &Path) -> usize {
        fs::read_dir(dir)
            .unwrap()
            .filter(|entry| {
                entry
                    .as_ref()
                    .unwrap()
                    .path()
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("png"))
            })
            .count()
    }

    #[test]
    fn saves_rgba_frame_and_returns_gallery_entry() {
        let temp = TempDir::new("save");
        let mut service = ScreenshotService::new_with_dir(temp.0.clone());
        let result = capture(
            &mut service,
            Path::new(r"C:\Media\My Movie (2024).mkv"),
            STAMP,
            12.5,
            255,
        );
        assert!(result.saved);
        assert_eq!(
            result.screenshot.path.file_name().and_then(|n| n.to_str()),
            Some("My_Movie_2024-20261130T120000.png")
        );
        assert_eq!(result.screenshot.media_name, "My_Movie_2024");
        assert_eq!(result.screenshot.dimensions, Some((2, 1)));
        assert!(result.screenshot.path.is_file());
    }

    #[test]
    fn collision_suffix_never_overwrites_an_existing_file() {
        let temp = TempDir::new("collision");
        let taken = write_shot(&temp.0, "clip.mkv", STAMP, 10);
        let original = fs::read(&taken).unwrap();
        let mut service = ScreenshotService::new_with_dir(temp.0.clone());
        let first = capture(&mut service, Path::new("clip.mkv"), STAMP, 1.0, 20);
        let second = capture(&mut service, Path::new("clip.mkv"), STAMP, 2.0, 30);
        assert_eq!(
            first.screenshot.path.file_name().and_then(|n| n.to_str()),
            Some("clip-20261130T120000-1.png")
        );
        assert_eq!(
            second.screenshot.path.file_name().and_then(|n| n.to_str()),
            Some("clip-20261130T120000-2.png")
        );
        assert_eq!(fs::read(&taken).unwrap(), original);
    }

    #[test]
    fn identical_frame_and_position_are_deduplicated() {
        let temp = TempDir::new("dedupe");
        let mut service = ScreenshotService::new_with_dir(temp.0.clone());
        let media = Path::new("clip.mkv");
        let first = capture(&mut service, media, STAMP, 12.34, 40);
        let second = capture(&mut service, media, STAMP, 12.34, 40);
        assert!(first.saved);
        assert!(!second.saved);
        assert_eq!(second.screenshot.path, first.screenshot.path);
        assert_eq!(png_count(&temp.0), 1);

        let later = capture(&mut service, media, STAMP, 13.0, 40);
        assert!(later.saved);
        assert_eq!(png_count(&temp.0), 2);
    }

    #[test]
    fn invalid_geometry_and_oversized_frames_are_rejected() {
        let temp = TempDir::new("invalid");
        let mut service =
            ScreenshotService::new_with_dir(temp.0.clone()).with_limits(ServiceLimits {
                max_frame_bytes: 8,
                ..ServiceLimits::default()
            });
        for frame in [
            FramePixels {
                width: 0,
                height: 1,
                data: &[],
                format: PixelFormat::Rgba,
            },
            FramePixels {
                width: u32::MAX,
                height: u32::MAX,
                data: &[],
                format: PixelFormat::Rgba,
            },
            FramePixels {
                width: 2,
                height: 1,
                data: &[0; 4],
                format: PixelFormat::Rgba,
            },
            FramePixels {
                width: 2,
                height: 2,
                data: &[0; 16],
                format: PixelFormat::Rgba,
            },
        ] {
            assert!(matches!(
                service.capture(CaptureRequest {
                    frame,
                    media: Path::new("clip.mkv"),
                    timestamp: 1.0,
                    stamp: Some(STAMP),
                }),
                Err(ScreenshotServiceError::Frame(_))
            ));
        }
        assert_eq!(png_count(&temp.0), 0);
    }

    #[test]
    fn screenshot_dir_uses_settings_then_injected_fallback() {
        let temp = TempDir::new("dir");
        let configured = temp.0.join("configured");
        let fallback = temp.0.join("fallback");
        let settings = Settings {
            screenshot_dir: Some(configured.clone()),
            ..Settings::default()
        };
        assert_eq!(resolve_screenshot_dir(&settings).unwrap(), configured);
        assert_eq!(
            resolve_screenshot_dir_with(&settings, Some(fallback.clone())).unwrap(),
            configured
        );

        let empty = Settings::default();
        assert_eq!(
            resolve_screenshot_dir_with(&empty, Some(fallback.clone())).unwrap(),
            fallback
        );
        assert!(resolve_screenshot_dir_with(&empty, None).is_err());
        let service = ScreenshotService::new_with_fallback(&empty, Some(fallback.clone())).unwrap();
        assert_eq!(service.dir(), fallback);
    }

    #[test]
    fn gallery_lists_filters_and_builds_plans() {
        let temp = TempDir::new("gallery");
        let mut service = ScreenshotService::new_with_dir(temp.0.clone());
        let first = capture(
            &mut service,
            Path::new("movie-one.mkv"),
            "20260101T120000",
            1.0,
            1,
        );
        capture(
            &mut service,
            Path::new("movie-two.mkv"),
            "20260201T120000",
            2.0,
            2,
        );

        assert_eq!(service.list(&GalleryFilter::default()).unwrap().len(), 2);
        let filtered = service
            .list(&GalleryFilter {
                media: Some("TWO".into()),
                ..GalleryFilter::default()
            })
            .unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].media_name, "movie_two");

        let path = &first.screenshot.path;
        assert_eq!(service.open_plan_for(path).unwrap().path, *path);
        assert_eq!(service.reveal_plan_for(path).unwrap().path, *path);
        assert_eq!(
            service.delete_plan_for(std::slice::from_ref(path), false),
            Err(GalleryError::NotConfirmed)
        );
        let plan = service
            .delete_plan_for(std::slice::from_ref(path), true)
            .unwrap();
        assert_eq!(plan.moves.len(), 1);
        assert_eq!(plan.moves[0].from, *path);
        assert!(path.is_file(), "planning must not delete the screenshot");
        assert!(!plan.trash.exists());
    }

    #[test]
    fn cleanup_plan_applies_age_and_count_without_deleting() {
        let temp = TempDir::new("cleanup");
        write_shot(&temp.0, "old.mkv", "20251201T120000", 1);
        write_shot(&temp.0, "mid.mkv", "20260101T120000", 2);
        let newest = write_shot(&temp.0, "new.mkv", "20260201T120000", 3);
        let now = UNIX_EPOCH + Duration::from_secs(1_770_000_000);

        let aged = ScreenshotService::new_with_dir(temp.0.clone())
            .with_policy(CleanupPolicy {
                max_count: None,
                max_age: Some(Duration::from_secs(24 * 3600)),
            })
            .cleanup_plan(now)
            .unwrap();
        assert_eq!(aged.moves.len(), 2);
        assert!(aged.moves.iter().all(|move_| move_.from != newest));
        assert_eq!(png_count(&temp.0), 3);

        let counted = ScreenshotService::new_with_dir(temp.0.clone())
            .with_policy(CleanupPolicy {
                max_count: Some(1),
                max_age: None,
            })
            .cleanup_plan(now)
            .unwrap();
        assert_eq!(counted.moves.len(), 2);
        assert!(counted.moves.iter().all(|move_| move_.from != newest));
        assert_eq!(png_count(&temp.0), 3);
        assert!(!counted.trash.exists());
    }

    #[test]
    fn scan_and_dedupe_bounds_are_enforced() {
        let temp = TempDir::new("bounds");
        write_shot(&temp.0, "a.mkv", "20260101T120000", 1);
        write_shot(&temp.0, "b.mkv", "20260102T120000", 2);

        let strict = ScreenshotService::new_with_dir(temp.0.clone()).with_limits(ServiceLimits {
            scan: ScanLimits {
                max_entries: 1,
                ..ScanLimits::default()
            },
            ..ServiceLimits::default()
        });
        assert_eq!(
            strict.gallery().err(),
            Some(GalleryError::TooManyEntries { max: 1 })
        );

        let paged = ScreenshotService::new_with_dir(temp.0.clone()).with_limits(ServiceLimits {
            scan: ScanLimits {
                max_results: 1,
                ..ScanLimits::default()
            },
            ..ServiceLimits::default()
        });
        assert_eq!(paged.list(&GalleryFilter::default()).unwrap().len(), 1);
        assert!(paged.gallery().unwrap().truncated());

        let mut forgetful =
            ScreenshotService::new_with_dir(temp.0.clone()).with_limits(ServiceLimits {
                max_dedupe_entries: 1,
                ..ServiceLimits::default()
            });
        let media = Path::new("clip.mkv");
        assert!(capture(&mut forgetful, media, STAMP, 1.0, 10).saved);
        assert!(capture(&mut forgetful, media, STAMP, 2.0, 20).saved);
        assert!(
            capture(&mut forgetful, media, STAMP, 1.0, 10).saved,
            "an evicted key must be captured again"
        );
    }
}

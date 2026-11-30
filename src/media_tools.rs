//! Storage/UI-free helpers for the playback-utilities pillar: screenshot encoding
//! and media-info display. All functions are synchronous; callers handling large
//! frames should run them on a worker thread.

use std::collections::HashSet;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use image::{ImageFormat, RgbaImage};

use crate::player::format_time;
use crate::probe::{MediaInfo, TrackInfo};

/// Matches the engine's per-frame safety cap; anything larger is rejected before
/// allocating an encoder buffer.
const MAX_FRAME_BYTES: u64 = 512 * 1024 * 1024;
const MAX_NAME_LEN: usize = 80;
const MAX_COLLISIONS: usize = 10_000;
const MAX_LANGUAGES: usize = 32;

/// Channel order of the decoded frame passed to [`save_frame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    Rgba,
    Bgra,
}

/// Borrowed decoded frame. `data` must hold exactly `width * height * 4` bytes.
#[derive(Debug, Clone, Copy)]
pub struct FramePixels<'a> {
    pub width: u32,
    pub height: u32,
    pub data: &'a [u8],
    pub format: PixelFormat,
}

/// Explicit failures from screenshot encoding or directory setup. Callers can
/// show the message directly; no error is swallowed or logged here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaToolsError {
    InvalidGeometry(String),
    BufferLength {
        width: u32,
        height: u32,
        expected: usize,
        actual: usize,
    },
    Io(String),
    Encode(String),
    Collision(String),
}

impl fmt::Display for MediaToolsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidGeometry(message)
            | Self::Io(message)
            | Self::Encode(message)
            | Self::Collision(message) => f.write_str(message),
            Self::BufferLength {
                width,
                height,
                expected,
                actual,
            } => write!(
                f,
                "screenshot buffer for {width}x{height} is {actual} bytes; expected {expected}"
            ),
        }
    }
}

impl std::error::Error for MediaToolsError {}

/// Encode a decoded frame as a timestamped PNG under `dir`, returning the path
/// actually written. `stamp` is caller-supplied so callers can inject a fixed
/// value; use [`utc_timestamp`] for the normal case. An existing file is never
/// overwritten: `-1`, `-2`, … is appended until a free name is claimed.
pub fn save_frame(
    dir: &Path,
    media: &Path,
    stamp: &str,
    frame: FramePixels<'_>,
) -> Result<PathBuf, MediaToolsError> {
    let FramePixels {
        width,
        height,
        data,
        format,
    } = frame;
    let expected = frame_byte_len(width, height)?;
    if data.len() != expected {
        return Err(MediaToolsError::BufferLength {
            width,
            height,
            expected,
            actual: data.len(),
        });
    }

    // The image crate owns its buffer; convert BGRA once before encoding.
    let pixels = match format {
        PixelFormat::Rgba => data.to_vec(),
        PixelFormat::Bgra => {
            let mut pixels = data.to_vec();
            for pixel in pixels.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
            pixels
        }
    };
    let image = RgbaImage::from_raw(width, height, pixels).ok_or_else(|| {
        MediaToolsError::InvalidGeometry(format!("invalid {width}x{height} frame"))
    })?;

    fs::create_dir_all(dir).map_err(|e| {
        MediaToolsError::Io(format!(
            "could not create screenshot directory {}: {e}",
            dir.display()
        ))
    })?;

    let base = timestamped_filename(&suggested_screenshot_stem(media), stamp);
    let stem = base.strip_suffix(".png").unwrap_or(&base).to_owned();
    for attempt in 0..MAX_COLLISIONS {
        let name = if attempt == 0 {
            base.clone()
        } else {
            format!("{stem}-{attempt}.png")
        };
        let path = dir.join(name);
        // create_new claims the name atomically, so concurrent saves cannot clobber.
        let mut file = match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(MediaToolsError::Io(format!(
                    "could not create screenshot {}: {e}",
                    path.display()
                )))
            }
        };
        if let Err(e) = image.write_to(&mut file, ImageFormat::Png) {
            let _ = fs::remove_file(&path);
            return Err(MediaToolsError::Encode(format!(
                "could not encode screenshot {}: {e}",
                path.display()
            )));
        }
        if let Err(e) = file.flush() {
            let _ = fs::remove_file(&path);
            return Err(MediaToolsError::Io(format!(
                "could not flush screenshot {}: {e}",
                path.display()
            )));
        }
        return Ok(path);
    }
    Err(MediaToolsError::Collision(format!(
        "could not find a free screenshot name for {base} in {}",
        dir.display()
    )))
}

fn frame_byte_len(width: u32, height: u32) -> Result<usize, MediaToolsError> {
    if width == 0 || height == 0 {
        return Err(MediaToolsError::InvalidGeometry(format!(
            "invalid screenshot dimensions {width}x{height}"
        )));
    }
    let bytes = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| {
            MediaToolsError::InvalidGeometry(format!(
                "screenshot dimensions {width}x{height} overflow the RGBA frame size"
            ))
        })?;
    if bytes > MAX_FRAME_BYTES {
        return Err(MediaToolsError::InvalidGeometry(format!(
            "screenshot dimensions {width}x{height} need {bytes} bytes, above the {MAX_FRAME_BYTES}-byte limit"
        )));
    }
    usize::try_from(bytes).map_err(|_| {
        MediaToolsError::InvalidGeometry(format!(
            "screenshot dimensions {width}x{height} exceed this platform's buffer limit"
        ))
    })
}

/// Compact, sortable UTC stamp (`YYYYMMDDTHHMMSS`) for screenshot filenames.
pub fn utc_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}",
        tod / 3600,
        (tod % 3600) / 60,
        tod % 60
    )
}

// Inverse of days-from-civil (Howard Hinnant's algorithm), valid for our epoch range.
pub(crate) fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    if month <= 2 {
        year += 1;
    }
    (year, month as u32, day as u32)
}

/// Safe filename stem derived from a local path or URL's last path segment.
pub fn suggested_screenshot_stem(media: &Path) -> String {
    let text = media.to_string_lossy();
    let segment = if let Some((_, rest)) = text.split_once("://") {
        let path_start = rest.find(['/', '?', '#', '\\']).unwrap_or(rest.len());
        let path = &rest[path_start..];
        path.split(['?', '#'])
            .next()
            .unwrap_or("")
            .rsplit(['/', '\\'])
            .find(|part| !part.is_empty())
            .unwrap_or("screenshot")
    } else {
        text.rsplit(['/', '\\'])
            .find(|part| !part.is_empty())
            .unwrap_or("screenshot")
    };
    let segment = segment.split(['?', '#']).next().unwrap_or(segment);
    let stem = Path::new(segment)
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(segment);
    sanitize_component(stem, "screenshot")
}

/// Suggested `stem-stamp.png` name for a media path, with a caller-supplied stamp.
pub fn suggested_screenshot_name(media: &Path, stamp: &str) -> String {
    timestamped_filename(&suggested_screenshot_stem(media), stamp)
}

fn timestamped_filename(stem: &str, stamp: &str) -> String {
    format!(
        "{}-{}.png",
        sanitize_component(stem, "screenshot"),
        sanitize_component(stamp, "frame")
    )
}

/// Keep caller-supplied components from becoming paths or separator-laden names.
fn sanitize_component(input: &str, fallback: &str) -> String {
    let mut out = String::with_capacity(input.len().min(MAX_NAME_LEN));
    let mut separator = false;
    for ch in input.chars() {
        if out.len() >= MAX_NAME_LEN {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            if separator && !out.is_empty() {
                out.push('_');
            }
            separator = false;
            out.push(ch);
        } else {
            separator = true;
        }
    }
    let cleaned = out.trim_matches('_');
    if cleaned.is_empty() {
        fallback.to_owned()
    } else {
        cleaned.to_owned()
    }
}

/// Single-line, order-stable description for a media-info dialog or HUD.
/// Unknown values render as `unknown`, and absent track languages as `none`.
pub fn format_media_info(container: &str, info: &MediaInfo) -> String {
    let container = if container.trim().is_empty() {
        "unknown"
    } else {
        container.trim()
    };
    let resolution = if info.width > 0 && info.height > 0 {
        format!("{}x{}", info.width, info.height)
    } else {
        "unknown".to_owned()
    };
    let fps = if info.fps.is_finite() && info.fps > 0.0 {
        format!("{:.2}", info.fps)
    } else {
        "unknown".to_owned()
    };
    let video = if info.video_codec.is_empty() {
        "unknown"
    } else {
        &info.video_codec
    };
    let audio = if info.audio_codec.is_empty() {
        "unknown"
    } else {
        &info.audio_codec
    };
    single_line(format!(
        "Container: {container} | Duration: {} | Resolution: {resolution} | FPS: {fps} | Video: {video} | Audio: {audio} | Audio languages: {} | Subtitle languages: {}",
        format_time(info.duration),
        languages(&info.audio_tracks),
        languages(&info.subtitle_tracks)
    ))
}

fn languages(tracks: &[TrackInfo]) -> String {
    let mut seen = HashSet::new();
    let mut unique: Vec<&str> = Vec::new();
    for track in tracks {
        let Some(language) = track.language.as_deref() else {
            continue;
        };
        let language = language.trim();
        if language.is_empty()
            || language.eq_ignore_ascii_case("und")
            || language.eq_ignore_ascii_case("unknown")
        {
            continue;
        }
        if unique.len() < MAX_LANGUAGES && seen.insert(language.to_ascii_lowercase()) {
            unique.push(language);
        }
        if unique.len() == MAX_LANGUAGES {
            break;
        }
    }
    if unique.is_empty() {
        "none".to_owned()
    } else {
        unique.join(", ")
    }
}

fn single_line(text: String) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() || ch.is_control() {
            pending_space = !out.is_empty();
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            loop {
                let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir().join(format!(
                    "nova-media-tools-{label}-{}-{id}",
                    std::process::id()
                ));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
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

    fn frame(data: &[u8], format: PixelFormat) -> FramePixels<'_> {
        FramePixels {
            width: 2,
            height: 1,
            data,
            format,
        }
    }

    #[test]
    fn saves_rgba_frame_as_named_png() {
        let temp = TempDir::new("rgba");
        let path = save_frame(
            &temp.0,
            Path::new(r"C:\Media\My Movie (2024).mkv"),
            STAMP,
            frame(&[255, 0, 0, 255, 0, 255, 0, 128], PixelFormat::Rgba),
        )
        .unwrap();
        assert_eq!(
            path.file_name().and_then(|n| n.to_str()),
            Some("My_Movie_2024-20261130T120000.png")
        );
        let decoded = image::open(&path).unwrap().to_rgba8();
        assert_eq!(decoded.dimensions(), (2, 1));
        assert_eq!(decoded.into_raw(), vec![255, 0, 0, 255, 0, 255, 0, 128]);
    }

    #[test]
    fn converts_bgra_to_rgba_when_saving() {
        let temp = TempDir::new("bgra");
        let path = save_frame(
            &temp.0,
            Path::new("clip.mkv"),
            STAMP,
            frame(&[10, 20, 30, 255, 40, 50, 60, 255], PixelFormat::Bgra),
        )
        .unwrap();
        let decoded = image::open(&path).unwrap().to_rgba8();
        assert_eq!(decoded.into_raw(), vec![30, 20, 10, 255, 60, 50, 40, 255]);
    }

    #[test]
    fn collisions_get_a_numeric_suffix_without_overwriting() {
        let temp = TempDir::new("collision");
        let existing = temp.0.join(format!("clip-{STAMP}.png"));
        fs::write(&existing, b"keep me").unwrap();
        let pixels = [7, 8, 9, 255, 10, 11, 12, 255];
        let first = save_frame(
            &temp.0,
            Path::new("clip.mkv"),
            STAMP,
            frame(&pixels, PixelFormat::Rgba),
        )
        .unwrap();
        let second = save_frame(
            &temp.0,
            Path::new("clip.mkv"),
            STAMP,
            frame(&pixels, PixelFormat::Rgba),
        )
        .unwrap();
        assert_eq!(
            first.file_name().and_then(|n| n.to_str()),
            Some("clip-20261130T120000-1.png")
        );
        assert_eq!(
            second.file_name().and_then(|n| n.to_str()),
            Some("clip-20261130T120000-2.png")
        );
        assert_eq!(fs::read(&existing).unwrap(), b"keep me");
    }

    #[test]
    fn rejects_absurd_geometry_and_wrong_buffer_sizes() {
        let temp = TempDir::new("invalid");
        let media = Path::new("clip.mkv");
        assert!(matches!(
            save_frame(
                &temp.0,
                media,
                STAMP,
                FramePixels {
                    width: 0,
                    height: 1,
                    data: &[],
                    format: PixelFormat::Rgba,
                }
            )
            .unwrap_err(),
            MediaToolsError::InvalidGeometry(_)
        ));
        assert!(matches!(
            save_frame(
                &temp.0,
                media,
                STAMP,
                FramePixels {
                    width: u32::MAX,
                    height: u32::MAX,
                    data: &[],
                    format: PixelFormat::Rgba,
                }
            )
            .unwrap_err(),
            MediaToolsError::InvalidGeometry(_)
        ));
        assert!(matches!(
            save_frame(&temp.0, media, STAMP, frame(&[0; 4], PixelFormat::Rgba)).unwrap_err(),
            MediaToolsError::BufferLength {
                expected: 8,
                actual: 4,
                ..
            }
        ));
    }

    #[test]
    fn creates_missing_directory_and_reports_files_as_errors() {
        let temp = TempDir::new("dir");
        let nested = temp.0.join("shots").join("nested");
        let path = save_frame(
            &nested,
            Path::new("clip.mkv"),
            STAMP,
            frame(&[1, 2, 3, 255, 4, 5, 6, 255], PixelFormat::Rgba),
        )
        .unwrap();
        assert!(path.is_file());

        let blocked = temp.0.join("not-a-directory");
        fs::write(&blocked, b"x").unwrap();
        let error = save_frame(
            &blocked,
            Path::new("clip.mkv"),
            STAMP,
            frame(&[1, 2, 3, 255, 4, 5, 6, 255], PixelFormat::Rgba),
        )
        .unwrap_err();
        assert!(matches!(error, MediaToolsError::Io(_)));
    }

    #[test]
    fn media_info_string_is_stable_and_handles_unknowns() {
        let info = MediaInfo {
            duration: 125.0,
            width: 1920,
            height: 1080,
            fps: 30_000.0 / 1_001.0,
            video_codec: "h264".into(),
            audio_codec: "aac".into(),
            has_video: true,
            has_audio: true,
            audio_tracks: vec![
                TrackInfo {
                    language: Some("eng".into()),
                    ..TrackInfo::default()
                },
                TrackInfo {
                    language: Some("fra".into()),
                    ..TrackInfo::default()
                },
                TrackInfo {
                    language: Some("eng".into()),
                    ..TrackInfo::default()
                },
                TrackInfo {
                    language: Some("und".into()),
                    ..TrackInfo::default()
                },
            ],
            subtitle_tracks: vec![TrackInfo {
                language: Some("eng".into()),
                ..TrackInfo::default()
            }],
            ..MediaInfo::default()
        };
        let expected = "Container: matroska | Duration: 2:05 | Resolution: 1920x1080 | FPS: 29.97 | Video: h264 | Audio: aac | Audio languages: eng, fra | Subtitle languages: eng";
        assert_eq!(format_media_info("matroska", &info), expected);
        assert_eq!(format_media_info("matroska", &info), expected);

        let empty = format_media_info("", &MediaInfo::default());
        assert_eq!(
            empty,
            "Container: unknown | Duration: 0:00 | Resolution: unknown | FPS: unknown | Video: unknown | Audio: unknown | Audio languages: none | Subtitle languages: none"
        );
    }

    #[test]
    fn media_info_deduplicates_and_caps_languages_and_stays_one_line() {
        let tracks = (0..(MAX_LANGUAGES + 8))
            .map(|index| TrackInfo {
                language: Some(format!("lang{index:02}")),
                ..TrackInfo::default()
            })
            .collect();
        let info = MediaInfo {
            audio_tracks: tracks,
            ..MediaInfo::default()
        };
        let formatted = format_media_info("matroska", &info);
        let languages = formatted
            .split("Audio languages: ")
            .nth(1)
            .unwrap()
            .split(" | ")
            .next()
            .unwrap();
        assert_eq!(languages.split(", ").count(), MAX_LANGUAGES);
        assert!(languages.contains("lang00") && languages.contains("lang31"));
        assert!(!languages.contains("lang32"));

        let hostile = MediaInfo {
            video_codec: "h264\r\nInjected".into(),
            audio_codec: "aac\0hidden".into(),
            audio_tracks: vec![
                TrackInfo {
                    language: Some("eng".into()),
                    ..TrackInfo::default()
                },
                TrackInfo {
                    language: Some("ENG".into()),
                    ..TrackInfo::default()
                },
                TrackInfo {
                    language: Some("fra\nspa".into()),
                    ..TrackInfo::default()
                },
            ],
            ..MediaInfo::default()
        };
        let formatted = format_media_info("matroska\nforged", &hostile);
        assert!(!formatted.chars().any(char::is_control), "{formatted:?}");
        assert!(formatted.contains("Container: matroska forged"));
        assert!(formatted.contains("Video: h264 Injected"));
        assert!(formatted.contains("Audio: aac hidden"));
        assert!(formatted.contains("Audio languages: eng, fra spa"));
    }

    #[test]
    fn suggested_names_sanitize_paths_urls_and_stamps() {
        assert_eq!(
            suggested_screenshot_stem(Path::new(r"C:\Media\My Movie (2024).mkv")),
            "My_Movie_2024"
        );
        assert_eq!(
            suggested_screenshot_name(
                Path::new("https://example.test/path/clip.mp4?token=secret"),
                STAMP
            ),
            "clip-20261130T120000.png"
        );
        assert_eq!(suggested_screenshot_stem(Path::new("..\\")), "screenshot");
        assert_eq!(timestamped_filename("a/b", "../evil"), "a_b-evil.png");
    }

    #[test]
    fn screenshot_names_never_use_url_authority_or_userinfo() {
        for url in [
            "https://alice:password@example.test",
            "https://alice:password@example.test/",
            "https://alice:password@example.test?token=secret",
            "https://alice:password@example.test#fragment",
            "ftp://alice:password@example.test",
        ] {
            let stem = suggested_screenshot_stem(Path::new(url));
            assert_eq!(stem, "screenshot", "{url}");
            assert!(!stem.contains("alice") && !stem.contains("password"));
        }
        assert_eq!(
            suggested_screenshot_stem(Path::new(
                "https://alice:password@example.test/media/clip.mp4?token=secret"
            )),
            "clip"
        );
    }

    #[test]
    fn utc_timestamp_has_a_stable_shape() {
        let stamp = utc_timestamp();
        assert_eq!(stamp.len(), 15);
        assert_eq!(&stamp[8..9], "T");
        assert!(stamp
            .chars()
            .enumerate()
            .all(|(i, ch)| i == 8 || ch.is_ascii_digit()));
    }
}

//! Bounded artwork thumbnails stored without UI, network or database access.
//!
//! Entries are normalized to PNG. Modification times provide best-effort LRU
//! eviction, so cache readers should call [`ArtworkCache::get`] before reuse.

use std::fs::{self, OpenOptions};
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use image::codecs::png::PngEncoder;
use image::{ColorType, DynamicImage, ImageDecoder, ImageEncoder, ImageReader, RgbaImage};

const THUMBNAIL_SIZE: u32 = 512;
const CACHE_EXTENSION: &str = "png";

/// Resource limits for source images and the cache as a whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArtworkLimits {
    pub max_bytes: usize,
    pub max_width: u32,
    pub max_height: u32,
    pub max_pixels: u64,
    pub max_cache_bytes: u64,
}

impl Default for ArtworkLimits {
    fn default() -> Self {
        Self {
            max_bytes: 16 * 1024 * 1024,
            max_width: 8192,
            max_height: 8192,
            max_pixels: 16 * 1024 * 1024,
            max_cache_bytes: 256 * 1024 * 1024,
        }
    }
}

/// Stable input identity for a cached thumbnail.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ArtworkKey {
    Provider {
        provider: String,
        id: String,
        role: String,
    },
    Local(PathBuf),
}

impl ArtworkKey {
    pub fn provider(
        provider: impl Into<String>,
        id: impl Into<String>,
        role: impl Into<String>,
    ) -> Self {
        Self::Provider {
            provider: provider.into(),
            id: id.into(),
            role: role.into(),
        }
    }

    pub fn local(path: impl Into<PathBuf>) -> Self {
        Self::Local(path.into())
    }

    pub(crate) fn file_stem(&self) -> String {
        // FNV-1a is stable across processes. Length-prefixed fields keep provider,
        // id and role boundaries unambiguous.
        let mut hash = 0x6c62272e07bb014262b821756295c58du128;
        let mut add = |part: &[u8]| {
            for byte in (part.len() as u64).to_le_bytes() {
                hash ^= u128::from(byte);
                hash = hash.wrapping_mul(0x0000000001000000000000000000013b);
            }
            for byte in part {
                hash ^= u128::from(*byte);
                hash = hash.wrapping_mul(0x0000000001000000000000000000013b);
            }
        };
        match self {
            Self::Provider { provider, id, role } => {
                add(b"provider");
                add(provider.as_bytes());
                add(id.as_bytes());
                add(role.as_bytes());
            }
            Self::Local(path) => {
                add(b"local");
                add(path.as_os_str().as_encoded_bytes());
            }
        }
        format!("{hash:032x}")
    }
}

/// Filesystem cache for validated, aspect-preserving artwork thumbnails.
#[derive(Debug, Clone)]
pub struct ArtworkCache {
    root: PathBuf,
    limits: ArtworkLimits,
}

impl ArtworkCache {
    /// Use a caller-supplied cache root, such as a temporary test directory.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            limits: ArtworkLimits::default(),
        }
    }

    pub fn with_limits(mut self, limits: ArtworkLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Root directory used for cached entries.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Decode and validate source bytes, then atomically cache a PNG thumbnail.
    pub fn store(&self, key: &ArtworkKey, bytes: &[u8]) -> Result<PathBuf, String> {
        if bytes.len() > self.limits.max_bytes {
            return Err(format!(
                "artwork is {} bytes; limit is {}",
                bytes.len(),
                self.limits.max_bytes
            ));
        }

        let mut reader = ImageReader::new(Cursor::new(bytes))
            .with_guessed_format()
            .map_err(|error| format!("detect artwork format: {error}"))?;
        let max_decoded_bytes = self.limits.max_pixels.saturating_mul(16);
        let mut decoder_limits = image::Limits::default();
        decoder_limits.max_image_width = Some(self.limits.max_width);
        decoder_limits.max_image_height = Some(self.limits.max_height);
        decoder_limits.max_alloc = Some(max_decoded_bytes);
        reader.limits(decoder_limits);
        let decoder = reader
            .into_decoder()
            .map_err(|error| format!("read artwork decoder: {error}"))?;
        let (width, height) = decoder.dimensions();
        validate_dimensions(width, height, &self.limits)?;
        if decoder.total_bytes() > max_decoded_bytes {
            return Err(format!(
                "artwork decode needs {} bytes; limit is {max_decoded_bytes}",
                decoder.total_bytes()
            ));
        }
        let image = DynamicImage::from_decoder(decoder)
            .map_err(|error| format!("decode artwork: {error}"))?;
        let thumbnail = if image.width() > THUMBNAIL_SIZE || image.height() > THUMBNAIL_SIZE {
            image.thumbnail(THUMBNAIL_SIZE, THUMBNAIL_SIZE)
        } else {
            image
        }
        .into_rgba8();
        let thumbnail_bytes = encode_png(&thumbnail)?;

        if thumbnail_bytes.len() as u64 > self.limits.max_cache_bytes {
            return Err(format!(
                "artwork thumbnail is {} bytes; cache limit is {}",
                thumbnail_bytes.len(),
                self.limits.max_cache_bytes
            ));
        }

        fs::create_dir_all(&self.root)
            .map_err(|error| format!("create artwork cache {}: {error}", self.root.display()))?;
        let path = self.path_for(key);
        atomic_write(&path, &thumbnail_bytes)?;
        self.evict(&path)?;
        Ok(path)
    }

    /// Return a cached thumbnail and mark it as recently used.
    pub fn get(&self, key: &ArtworkKey) -> Result<Option<PathBuf>, String> {
        let path = self.path_for(key);
        let metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("stat artwork {}: {error}", path.display())),
        };
        if !metadata.is_file() {
            return Ok(None);
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|error| format!("open artwork {}: {error}", path.display()))?;
        file.set_modified(SystemTime::now())
            .map_err(|error| format!("touch artwork {}: {error}", path.display()))?;
        Ok(Some(path))
    }

    fn path_for(&self, key: &ArtworkKey) -> PathBuf {
        self.root
            .join(format!("{}.{CACHE_EXTENSION}", key.file_stem()))
    }

    fn evict(&self, newest: &Path) -> Result<(), String> {
        // shortcut: timestamp LRU cannot serialize concurrent processes,
        // add locking if strict caps are required.
        let mut entries = Vec::new();
        let mut total = 0u64;
        for entry in fs::read_dir(&self.root)
            .map_err(|error| format!("read artwork cache {}: {error}", self.root.display()))?
        {
            let entry = entry.map_err(|error| format!("read artwork cache entry: {error}"))?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !is_cache_file(&name) {
                continue;
            }
            let metadata = entry
                .metadata()
                .map_err(|error| format!("stat artwork {}: {error}", entry.path().display()))?;
            if !metadata.is_file() {
                continue;
            }
            total = total.saturating_add(metadata.len());
            entries.push(CacheEntry {
                modified: metadata.modified().unwrap_or(UNIX_EPOCH),
                path: entry.path(),
                len: metadata.len(),
            });
        }
        entries.sort_by(
            |left, right| match (left.path == newest, right.path == newest) {
                (true, false) => std::cmp::Ordering::Greater,
                (false, true) => std::cmp::Ordering::Less,
                _ => left
                    .modified
                    .cmp(&right.modified)
                    .then_with(|| left.path.cmp(&right.path)),
            },
        );

        for entry in entries {
            if total <= self.limits.max_cache_bytes {
                break;
            }
            fs::remove_file(&entry.path)
                .map_err(|error| format!("remove artwork {}: {error}", entry.path.display()))?;
            total = total.saturating_sub(entry.len);
        }
        Ok(())
    }
}

impl Default for ArtworkCache {
    fn default() -> Self {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        Self::new(base.join("nova-player").join("artwork"))
    }
}

#[derive(Debug)]
struct CacheEntry {
    modified: SystemTime,
    path: PathBuf,
    len: u64,
}

fn validate_dimensions(width: u32, height: u32, limits: &ArtworkLimits) -> Result<(), String> {
    if width == 0 || height == 0 {
        return Err("artwork dimensions must be nonzero".into());
    }
    if width > limits.max_width || height > limits.max_height {
        return Err(format!(
            "artwork dimensions {width}x{height} exceed {}x{}",
            limits.max_width, limits.max_height
        ));
    }
    let pixels = u64::from(width) * u64::from(height);
    if pixels > limits.max_pixels {
        return Err(format!(
            "artwork has {pixels} pixels; limit is {}",
            limits.max_pixels
        ));
    }
    Ok(())
}

fn encode_png(image: &RgbaImage) -> Result<Vec<u8>, String> {
    let mut output = Cursor::new(Vec::new());
    PngEncoder::new(&mut output)
        .write_image(
            image.as_raw(),
            image.width(),
            image.height(),
            ColorType::Rgba8.into(),
        )
        .map_err(|error| format!("encode artwork thumbnail: {error}"))?;
    Ok(output.into_inner())
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let (mut file, temp) = loop {
        let mut name = path.as_os_str().to_os_string();
        name.push(format!(
            ".tmp-{}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        let temp = path.with_file_name(name);
        match OpenOptions::new().write(true).create_new(true).open(&temp) {
            Ok(file) => break (file, temp),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!(
                    "create artwork temp file {}: {error}",
                    temp.display()
                ))
            }
        }
    };

    let result = (|| -> Result<(), String> {
        file.write_all(bytes)
            .map_err(|error| format!("write artwork temp file {}: {error}", temp.display()))?;
        file.sync_all()
            .map_err(|error| format!("flush artwork temp file {}: {error}", temp.display()))?;
        drop(file);
        fs::rename(&temp, path)
            .map_err(|error| format!("replace artwork {}: {error}", path.display()))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn is_cache_file(name: &str) -> bool {
    name.strip_suffix(".png")
        .is_some_and(|stem| stem.len() == 32 && stem.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::jpeg::JpegEncoder;
    use image::{ImageFormat, RgbImage};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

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
                "nova-artwork-test-{label}-{}-{id}-{nanos}",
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

    fn png(width: u32, height: u32) -> Vec<u8> {
        let image = RgbaImage::from_fn(width, height, |x, y| {
            image::Rgba([(x % 256) as u8, (y % 256) as u8, 40, 255])
        });
        encode_png(&image).unwrap()
    }

    fn jpeg(width: u32, height: u32) -> Vec<u8> {
        let image = RgbImage::from_pixel(width, height, image::Rgb([20, 80, 160]));
        let mut output = Cursor::new(Vec::new());
        JpegEncoder::new_with_quality(&mut output, 90)
            .write_image(
                image.as_raw(),
                image.width(),
                image.height(),
                ColorType::Rgb8.into(),
            )
            .unwrap();
        output.into_inner()
    }

    fn read_png(path: &Path) -> RgbaImage {
        let reader = ImageReader::new(Cursor::new(fs::read(path).unwrap()))
            .with_guessed_format()
            .unwrap();
        assert_eq!(reader.format(), Some(ImageFormat::Png));
        reader.decode().unwrap().into_rgba8()
    }

    fn cache_files(root: &Path) -> Vec<PathBuf> {
        fs::read_dir(root)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect()
    }

    #[test]
    fn keys_are_deterministic_and_domain_separated() {
        let key = ArtworkKey::provider("tmdb", "123", "poster");
        assert_eq!(
            key.file_stem(),
            ArtworkKey::provider("tmdb", "123", "poster").file_stem()
        );
        assert_eq!(key.file_stem().len(), 32);
        assert_ne!(
            key.file_stem(),
            ArtworkKey::provider("tmdb", "123", "fanart").file_stem()
        );
        assert_ne!(
            key.file_stem(),
            ArtworkKey::provider("tmdb", "124", "poster").file_stem()
        );
        assert_ne!(
            key.file_stem(),
            ArtworkKey::provider("tvdb", "123", "poster").file_stem()
        );
        assert_ne!(
            key.file_stem(),
            ArtworkKey::local("tmdb/123/poster").file_stem()
        );
        assert_ne!(
            ArtworkKey::provider("tmdb:123", "", "poster").file_stem(),
            ArtworkKey::provider("tmdb", "123:poster", "").file_stem()
        );
    }

    #[test]
    fn caches_png_and_jpeg_as_bounded_png_thumbnails() {
        let temp = TempDir::new("formats");
        let cache = ArtworkCache::new(&temp.0);
        let poster = ArtworkKey::provider("tmdb", "123", "poster");
        let path = cache.store(&poster, &png(1024, 512)).unwrap();
        assert_eq!(path.extension(), Some(std::ffi::OsStr::new("png")));
        let thumbnail = read_png(&path);
        assert_eq!((thumbnail.width(), thumbnail.height()), (512, 256));
        assert_eq!(cache.get(&poster).unwrap(), Some(path));

        let fanart = ArtworkKey::provider("tmdb", "123", "fanart");
        let path = cache.store(&fanart, &jpeg(128, 1024)).unwrap();
        let thumbnail = read_png(&path);
        assert_eq!((thumbnail.width(), thumbnail.height()), (64, 512));
        assert_eq!(cache_files(&temp.0).len(), 2);
    }

    #[test]
    fn rejects_corrupt_and_oversized_images() {
        let temp = TempDir::new("limits");
        let cache = ArtworkCache::new(&temp.0);
        let key = ArtworkKey::local("poster.jpg");
        assert!(cache.store(&key, b"not an image").is_err());

        let bytes = png(40, 30);
        let too_many_bytes = ArtworkLimits {
            max_bytes: bytes.len() - 1,
            ..ArtworkLimits::default()
        };
        assert!(cache
            .clone()
            .with_limits(too_many_bytes)
            .store(&key, &bytes)
            .is_err());
        let too_wide = ArtworkLimits {
            max_width: 39,
            ..ArtworkLimits::default()
        };
        assert!(cache
            .clone()
            .with_limits(too_wide)
            .store(&key, &bytes)
            .is_err());
        let too_many_pixels = ArtworkLimits {
            max_pixels: 1199,
            ..ArtworkLimits::default()
        };
        assert!(cache
            .with_limits(too_many_pixels)
            .store(&key, &bytes)
            .is_err());
        assert!(cache_files(&temp.0).is_empty());
    }

    #[test]
    fn atomic_overwrite_replaces_valid_image_and_keeps_it_on_decode_failure() {
        let temp = TempDir::new("overwrite");
        let cache = ArtworkCache::new(&temp.0);
        let key = ArtworkKey::local(r"C:\library\poster.png");
        let path = cache.store(&key, &png(20, 10)).unwrap();
        cache.store(&key, &png(12, 24)).unwrap();
        let thumbnail = read_png(&path);
        assert_eq!((thumbnail.width(), thumbnail.height()), (12, 24));
        let before = fs::read(&path).unwrap();

        assert!(cache.store(&key, b"corrupt").is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(cache_files(&temp.0), vec![path]);
    }

    #[test]
    fn evicts_least_recently_used_entries_to_the_size_cap() {
        let temp = TempDir::new("eviction");
        let bytes = png(8, 8);
        let cache = ArtworkCache::new(&temp.0).with_limits(ArtworkLimits {
            max_cache_bytes: bytes.len() as u64 * 2,
            ..ArtworkLimits::default()
        });
        let first = ArtworkKey::provider("tmdb", "1", "poster");
        let second = ArtworkKey::provider("tmdb", "2", "poster");
        let third = ArtworkKey::provider("tmdb", "3", "poster");
        let first_path = cache.store(&first, &bytes).unwrap();
        let second_path = cache.store(&second, &bytes).unwrap();

        OpenOptions::new()
            .read(true)
            .write(true)
            .open(&second_path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(1))
            .unwrap();
        assert_eq!(cache.get(&first).unwrap(), Some(first_path.clone()));
        let third_path = cache.store(&third, &bytes).unwrap();

        assert_eq!(cache.get(&first).unwrap(), Some(first_path));
        assert_eq!(cache.get(&second).unwrap(), None);
        assert_eq!(cache.get(&third).unwrap(), Some(third_path));
        assert_eq!(cache_files(&temp.0).len(), 2);
    }
}

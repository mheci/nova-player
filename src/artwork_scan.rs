//! Local artwork discovery for library items.
//!
//! This module is storage-, network- and UI-free: it looks only at files directly
//! inside one directory, so it cannot recurse into other folders or follow a
//! symlink cycle. Kodi-style names are recognised (`poster.jpg`, `fanart.jpg`,
//! `<stem>-poster.jpg`, `<stem>.fanart.jpg`, `folder.jpg`, `cover.png`, ...).
//! Results are ordered by art kind, then by how explicitly the name identifies
//! the item, then by name; duplicates are collapsed by path identity.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::library::{self, MediaKind};
use crate::player;

/// Declaration order is the discovery priority: poster, fanart, backdrop, thumb.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ArtworkKind {
    Poster,
    Fanart,
    Backdrop,
    Thumb,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Artwork {
    pub path: PathBuf,
    pub kind: ArtworkKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ArtworkScope {
    /// One media file, or a single movie in its own folder.
    Movie,
    /// A lone episode, or a folder whose media files are all one show's episodes.
    Show,
    /// Several media files with no single show identity; only folder art applies.
    Ambiguous,
    #[default]
    Empty,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArtworkScan {
    pub scope: ArtworkScope,
    pub artwork: Vec<Artwork>,
}

/// Only bitmapped still-image formats are artwork; media such as `.gif` files
/// that the player also treats as video is still valid cover art here.
pub fn is_image(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref(),
        Some("jpg" | "jpeg" | "jpe" | "jfif" | "png" | "webp" | "bmp" | "gif" | "tif" | "tiff")
    )
}

/// Discover artwork beside a media file or inside a folder.
///
/// A file is scanned in its own parent directory; a folder is classified by the
/// media files directly inside it. Neither form visits subdirectories.
pub fn discover(path: &Path) -> Result<ArtworkScan, String> {
    let metadata = fs::metadata(path)
        .map_err(|e| format!("{}: could not inspect path: {e}", path.display()))?;

    let (dir, scope, media_stems): (PathBuf, ArtworkScope, Vec<String>) = if metadata.is_dir() {
        let (scope, stems) = classify_folder(path);
        (path.to_owned(), scope, stems)
    } else if metadata.is_file() {
        if !player::is_media(path) || player::is_playlist(path) {
            return Err(format!("{}: not an indexable media file", path.display()));
        }
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let scope = if is_episode(&stem) {
            ArtworkScope::Show
        } else {
            ArtworkScope::Movie
        };
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        (dir.to_owned(), scope, vec![stem])
    } else {
        return Err(format!("{}: not a file or folder", path.display()));
    };

    let folder_stem = dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stems = target_stems(scope, &media_stems, &folder_stem);
    let mut best: HashMap<String, (Rank, Artwork)> = HashMap::new();

    for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
        let candidate = entry.path();
        if !is_image(&candidate) {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() || !candidate.is_file() {
            continue;
        }
        let Some(name) = candidate.file_stem().map(|s| s.to_string_lossy()) else {
            continue;
        };
        let Some((art_kind, rank)) = classify_name(&name, &stems) else {
            continue;
        };
        let rank = Rank {
            kind: art_kind,
            specificity: rank.0,
            stem_index: rank.1,
            name: name.to_lowercase(),
        };
        let key = path_key(&candidate);
        if best.get(&key).is_none_or(|(old, _)| rank < *old) {
            best.insert(
                key,
                (
                    rank,
                    Artwork {
                        path: candidate,
                        kind: art_kind,
                    },
                ),
            );
        }
    }

    let mut ranked: Vec<_> = best.into_values().collect();
    ranked.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(ArtworkScan {
        scope,
        artwork: ranked.into_iter().map(|(_, art)| art).collect(),
    })
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Rank {
    kind: ArtworkKind,
    /// Explicit `<stem>-poster` beats a generic `poster`, which beats a bare `<stem>.jpg`.
    specificity: u8,
    stem_index: u8,
    name: String,
}

fn classify_name(name: &str, stems: &[String]) -> Option<(ArtworkKind, (u8, u8))> {
    let key = name_key(name);
    if let Some(kind) = kind_of(&key) {
        return Some((kind, (1, 0)));
    }
    for (index, stem) in stems.iter().enumerate() {
        let stem_key = name_key(stem);
        if key == stem_key {
            return Some((ArtworkKind::Poster, (2, index as u8)));
        }
        if let Some(suffix) = key
            .strip_prefix(&stem_key)
            .and_then(|s| s.strip_prefix('-'))
        {
            if let Some(kind) = kind_of(suffix) {
                return Some((kind, (0, index as u8)));
            }
        }
    }
    None
}

fn kind_of(word: &str) -> Option<ArtworkKind> {
    match word {
        "poster" | "folder" | "cover" => Some(ArtworkKind::Poster),
        "fanart" => Some(ArtworkKind::Fanart),
        "backdrop" => Some(ArtworkKind::Backdrop),
        "thumb" => Some(ArtworkKind::Thumb),
        _ => None,
    }
}

/// Case-insensitive and separator-insensitive, matching both `Movie-poster.jpg`
/// and `The.Movie.1999-poster.jpg` against their media stems.
fn name_key(name: &str) -> String {
    name.to_lowercase()
        .split(['.', '_', ' ', '-', '(', ')'])
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

fn is_episode(stem: &str) -> bool {
    library::parse_name(stem).kind == MediaKind::Episode
}

fn target_stems(scope: ArtworkScope, media_stems: &[String], folder_stem: &str) -> Vec<String> {
    match scope {
        ArtworkScope::Movie => {
            let mut stems = media_stems.to_vec();
            if !folder_stem.is_empty() {
                stems.push(folder_stem.to_owned());
            }
            stems.dedup_by(|a, b| name_key(a) == name_key(b));
            stems
        }
        ArtworkScope::Show => {
            if folder_stem.is_empty() {
                media_stems.to_vec()
            } else {
                vec![folder_stem.to_owned()]
            }
        }
        ArtworkScope::Ambiguous | ArtworkScope::Empty => Vec::new(),
    }
}

fn classify_folder(dir: &Path) -> (ArtworkScope, Vec<String>) {
    let mut media_stems = Vec::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if !player::is_media(&path) || player::is_playlist(&path) {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() || !path.is_file() {
            continue;
        }
        if let Some(stem) = path.file_stem().map(|s| s.to_string_lossy().into_owned()) {
            media_stems.push(stem);
        }
    }

    match media_stems.len() {
        0 => (ArtworkScope::Empty, Vec::new()),
        1 => {
            let scope = if is_episode(&media_stems[0]) {
                ArtworkScope::Show
            } else {
                ArtworkScope::Movie
            };
            (scope, media_stems)
        }
        _ => {
            let mut show: Option<String> = None;
            let mut consistent = true;
            for stem in &media_stems {
                let parsed = library::parse_name(stem);
                let Some(title) = parsed
                    .show_title
                    .filter(|_| parsed.kind == MediaKind::Episode)
                    .map(|title| title.to_lowercase())
                    .filter(|title| !title.is_empty())
                else {
                    consistent = false;
                    break;
                };
                match &show {
                    None => show = Some(title),
                    Some(known) if *known != title => {
                        consistent = false;
                        break;
                    }
                    Some(_) => {}
                }
            }
            (
                if consistent {
                    ArtworkScope::Show
                } else {
                    ArtworkScope::Ambiguous
                },
                Vec::new(),
            )
        }
    }
}

/// Windows folds path case, separators and `.` segments; elsewhere comparison
/// is exact. Mirrors the playlist identity rule without exposing its helper.
fn path_key(path: &Path) -> String {
    #[cfg(windows)]
    {
        path.components()
            .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
            .collect::<Vec<_>>()
            .join("\u{0}")
    }
    #[cfg(not(windows))]
    {
        path.to_string_lossy().into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "nova-artwork-{label}-{}-{id}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }

        fn write(&self, name: &str) -> PathBuf {
            let path = self.join(name);
            fs::write(&path, b"image").unwrap();
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn kinds(scan: &ArtworkScan) -> Vec<ArtworkKind> {
        scan.artwork.iter().map(|art| art.kind).collect()
    }

    #[test]
    fn discovers_kodi_naming_variants() {
        let temp = TempDir::new("names");
        let movie = temp.join("Movie.mkv");
        fs::write(&movie, b"media").unwrap();
        for name in [
            "poster.jpg",
            "fanart.jpeg",
            "backdrop.webp",
            "thumb.png",
            "folder.JPG",
            "cover.png",
            "Movie-poster.jpg",
            "Movie.fanart.jpg",
            "Movie.jpg",
        ] {
            temp.write(name);
        }

        let scan = discover(&movie).unwrap();
        assert_eq!(scan.scope, ArtworkScope::Movie);
        assert_eq!(
            kinds(&scan),
            vec![
                ArtworkKind::Poster,
                ArtworkKind::Poster,
                ArtworkKind::Poster,
                ArtworkKind::Poster,
                ArtworkKind::Poster,
                ArtworkKind::Fanart,
                ArtworkKind::Fanart,
                ArtworkKind::Backdrop,
                ArtworkKind::Thumb,
            ]
        );
        assert_eq!(
            scan.artwork.iter().map(|a| &a.path).collect::<Vec<_>>(),
            vec![
                &temp.join("Movie-poster.jpg"),
                &temp.join("cover.png"),
                &temp.join("folder.JPG"),
                &temp.join("poster.jpg"),
                &temp.join("Movie.jpg"),
                &temp.join("Movie.fanart.jpg"),
                &temp.join("fanart.jpeg"),
                &temp.join("backdrop.webp"),
                &temp.join("thumb.png"),
            ]
        );
    }

    #[test]
    fn matching_is_case_insensitive_and_dedupes_by_path() {
        let temp = TempDir::new("case");
        let movie = temp.join("The.Matrix.1999.mkv");
        fs::write(&movie, b"media").unwrap();
        let poster = temp.write("THE.MATRIX.1999-PoStEr.JPG");
        temp.write("POSTER.JPG");
        temp.write("FANART.PNG");
        temp.write("The.Matrix.1999.fAnArT.jpg");

        let scan = discover(&movie).unwrap();
        assert_eq!(scan.artwork[0].path, poster);
        assert_eq!(
            kinds(&scan)[..2],
            [ArtworkKind::Poster, ArtworkKind::Poster]
        );
        assert_eq!(
            scan.artwork.iter().map(|a| &a.path).collect::<Vec<_>>(),
            vec![
                &poster,
                &temp.join("POSTER.JPG"),
                &temp.join("The.Matrix.1999.fAnArT.jpg"),
                &temp.join("FANART.PNG"),
            ]
        );
        #[cfg(windows)]
        assert_eq!(
            path_key(Path::new(r"C:\Media\POSTER.JPG")),
            path_key(Path::new(r"c:\media\poster.jpg"))
        );
    }

    #[test]
    fn show_folder_uses_folder_art_and_episodes_share_one_show() {
        let temp = TempDir::new("show");
        let folder = temp.join("Show");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("Show.S01E01.mkv"), b"media").unwrap();
        fs::write(folder.join("Show.S01E02.mkv"), b"media").unwrap();
        fs::write(folder.join("poster.jpg"), b"image").unwrap();
        fs::write(folder.join("fanart.jpg"), b"image").unwrap();
        fs::write(folder.join("Show.S01E01-poster.jpg"), b"image").unwrap();
        fs::write(folder.join("Show-poster.jpg"), b"image").unwrap();

        let scan = discover(&folder).unwrap();
        assert_eq!(scan.scope, ArtworkScope::Show);
        assert_eq!(
            scan.artwork.iter().map(|a| &a.path).collect::<Vec<_>>(),
            vec![
                &folder.join("Show-poster.jpg"),
                &folder.join("poster.jpg"),
                &folder.join("fanart.jpg"),
            ]
        );

        let episode = discover(&folder.join("Show.S01E01.mkv")).unwrap();
        assert_eq!(episode.scope, ArtworkScope::Show);
        assert_eq!(episode.artwork, scan.artwork);
    }

    #[test]
    fn multiple_unrelated_media_files_are_ambiguous() {
        let temp = TempDir::new("ambiguous");
        fs::write(temp.join("Show.S01E01.mkv"), b"media").unwrap();
        fs::write(temp.join("Other.Show.S01E01.mkv"), b"media").unwrap();
        fs::write(temp.join("Movie.mkv"), b"media").unwrap();
        temp.write("poster.jpg");
        temp.write("Show-poster.jpg");
        temp.write("Show.S01E01-fanart.jpg");

        let scan = discover(&temp.0).unwrap();
        assert_eq!(scan.scope, ArtworkScope::Ambiguous);
        assert_eq!(kinds(&scan), vec![ArtworkKind::Poster]);
        assert_eq!(scan.artwork[0].path, temp.join("poster.jpg"));
    }

    #[test]
    fn no_artwork_keeps_the_scope_and_rejects_non_images_and_directories() {
        let temp = TempDir::new("empty");
        let movie = temp.join("Movie.mkv");
        fs::write(&movie, b"media").unwrap();
        temp.write("notes.txt");
        temp.write("poster.jpg.bak");
        fs::create_dir(temp.join("fanart.jpg")).unwrap();
        fs::create_dir(temp.join("nested")).unwrap();
        temp.write("nested/poster.jpg");

        assert_eq!(
            discover(&movie).unwrap(),
            ArtworkScan {
                scope: ArtworkScope::Movie,
                artwork: Vec::new(),
            }
        );
        assert_eq!(discover(&temp.0).unwrap().scope, ArtworkScope::Movie);
        assert_eq!(
            discover(&temp.join("nested")).unwrap().scope,
            ArtworkScope::Empty
        );
    }

    #[test]
    fn priority_is_kind_then_explicitness_then_name() {
        let temp = TempDir::new("precedence");
        let movie = temp.join("Movie.mkv");
        fs::write(&movie, b"media").unwrap();
        for name in [
            "thumb.jpg",
            "backdrop.jpg",
            "Movie-backdrop.jpg",
            "fanart.jpg",
            "folder.jpg",
            "Movie-fanart.jpg",
            "poster.jpg",
            "Movie-poster.jpg",
            "aaa-poster.jpg",
        ] {
            temp.write(name);
        }

        let scan = discover(&movie).unwrap();
        let names: Vec<_> = scan
            .artwork
            .iter()
            .map(|a| a.path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec![
                "Movie-poster.jpg",
                "folder.jpg",
                "poster.jpg",
                "Movie-fanart.jpg",
                "fanart.jpg",
                "Movie-backdrop.jpg",
                "backdrop.jpg",
                "thumb.jpg",
            ]
        );
        assert!(!names.iter().any(|name| name == "aaa-poster.jpg"));
    }

    #[test]
    fn is_image_only_accepts_image_extensions() {
        for name in ["a.jpg", "b.JPEG", "c.png", "d.WebP", "e.gif", "f.tiff"] {
            assert!(is_image(Path::new(name)), "{name}");
        }
        for name in [
            "a.txt",
            "b.nfo",
            "c.mp4",
            "d.jpg.bak",
            "poster",
            "movie.srt",
        ] {
            assert!(!is_image(Path::new(name)), "{name}");
        }
    }

    #[test]
    fn invalid_paths_are_errors() {
        let temp = TempDir::new("invalid");
        assert!(discover(&temp.join("missing.mkv")).is_err());
        let text = temp.join("notes.txt");
        fs::write(&text, b"notes").unwrap();
        assert!(discover(&text).is_err());
    }
}

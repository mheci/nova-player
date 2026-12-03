//! Player state shared by the UI: playlist, current track, timing helpers.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::probe::classify_source;

pub const MEDIA_EXTS: &[&str] = &[
    // video
    "mp4", "mkv", "webm", "avi", "mov", "m4v", "mpg", "mpeg", "ts", "m2ts", "mts", "vob", "wmv",
    "flv", "f4v", "3gp", "ogv", "rm", "rmvb", "asf", "divx", "mxf", "nut", "gif", "m3u", "m3u8",
    // audio
    "mp3", "flac", "ogg", "oga", "opus", "wav", "wma", "m4a", "aac", "aiff", "aif", "ape", "wv",
    "tta", "ac3", "dts", "mka", "au", "amr",
];

#[derive(Default)]
pub struct Playlist {
    pub items: Vec<PathBuf>,
    pub index: usize,
    /// Normalized keys of `items`; kept in sync so adds stay O(1) instead of O(n²).
    seen: HashSet<String>,
}

impl Playlist {
    pub fn add(&mut self, path: PathBuf) {
        // `items` is public, so rebuild if it was changed without going through us.
        if self.seen.len() != self.items.len() {
            self.seen = self.items.iter().map(|p| path_key(p)).collect();
        }
        if self.seen.insert(path_key(&path)) {
            self.items.push(path);
        }
    }

    /// Add media files directly inside `folder`, returning how many were newly added.
    /// Folder/entry errors are returned instead of being silently discarded.
    pub fn add_folder(&mut self, folder: &Path) -> Result<usize, String> {
        let entries = std::fs::read_dir(folder)
            .map_err(|e| format!("{}: could not read folder: {e}", folder.display()))?;
        let mut paths = Vec::new();
        for entry in entries {
            let entry = entry
                .map_err(|e| format!("{}: could not read folder entry: {e}", folder.display()))?;
            let path = entry.path();
            if path.is_file() && is_media(&path) {
                paths.push(path);
            }
        }
        paths.sort_by(|a, b| path_key(a).cmp(&path_key(b)).then_with(|| a.cmp(b)));
        let before = self.items.len();
        for path in paths {
            self.add(path);
        }
        Ok(self.items.len() - before)
    }

    pub fn current(&self) -> Option<&PathBuf> {
        self.items.get(self.index)
    }

    /// Next existing item, wrapping in a multi-item playlist. Returns `None` rather than
    /// restarting the only available item (including a lone survivor after file deletion).
    pub fn next_index(&self) -> Option<usize> {
        self.adjacent_existing_index(1)
    }

    /// Previous existing item, wrapping in a multi-item playlist. A lone item is a no-op.
    pub fn prev_index(&self) -> Option<usize> {
        self.adjacent_existing_index(self.items.len().saturating_sub(1))
    }

    fn adjacent_existing_index(&self, step: usize) -> Option<usize> {
        let len = self.items.len();
        if len == 0 || step == 0 {
            return None;
        }
        let current = self.index.min(len - 1);
        for offset in 1..=len {
            let candidate = (current + (offset % len) * step) % len;
            if self.items[candidate].is_file() {
                return (candidate != current).then_some(candidate);
            }
        }
        None
    }

    pub fn retain_current(&mut self, current: &Path) {
        let key = path_key(current);
        self.index = self
            .items
            .iter()
            .position(|path| path_key(path) == key)
            .unwrap_or(0)
            .min(self.items.len().saturating_sub(1));
    }

    /// Remove an item while keeping the index pointed at the same track when possible.
    /// If the current item is removed, select its successor or the new last item.
    pub fn remove(&mut self, index: usize) -> Option<PathBuf> {
        if index >= self.items.len() {
            return None;
        }
        let removed = self.items.remove(index);
        self.seen.remove(&path_key(&removed));
        if index < self.index {
            self.index -= 1;
        } else if index == self.index {
            self.index = index.min(self.items.len().saturating_sub(1));
        }
        self.index = self.index.min(self.items.len().saturating_sub(1));
        Some(removed)
    }
}

/// Case-normalized identity for dedup and ordering. On Windows, `components()` also folds
/// repeated separators, `.` segments and slash style; UNC/verbatim prefixes stay distinct
/// but are compared case-insensitively.
pub(crate) fn path_key(path: &Path) -> String {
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

/// Parse a local `.m3u`/`.m3u8` playlist into media locations.
/// Relative entries resolve against the playlist directory; network URLs and UNC paths stay verbatim.
/// HLS media manifests are rejected so the caller can hand them to FFmpeg/native.
pub fn parse_m3u(path: &Path) -> Result<Vec<PathBuf>, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("read playlist: {e}"))?;
    // M3U has no declared encoding; old lists are often Windows-1252. UTF-8 is
    // authoritative, with a byte-preserving Latin-1 fallback for the rest.
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => error
            .into_bytes()
            .iter()
            .map(|&byte| byte as char)
            .collect(),
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    if !text.trim_start().starts_with("#EXTM3U") {
        return Err("not an M3U playlist".into());
    }
    if is_hls_manifest(text) {
        return Err("HLS media manifest, not a playlist".into());
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut items = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if classify_source(Path::new(line)).is_remote() {
            items.push(PathBuf::from(line));
        } else {
            let candidate = Path::new(line);
            items.push(if candidate.is_absolute() {
                candidate.to_owned()
            } else {
                parent.join(candidate)
            });
        }
    }
    if items.is_empty() {
        return Err("playlist has no entries".into());
    }
    Ok(items)
}

pub fn is_playlist(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| matches!(e.to_ascii_lowercase().as_str(), "m3u" | "m3u8"))
        .unwrap_or(false)
}

pub fn is_hls_manifest(text: &str) -> bool {
    text.lines().any(|line| {
        let line = line.trim_start();
        line.starts_with("#EXT-X-TARGETDURATION")
            || line.starts_with("#EXT-X-STREAM-INF")
            || line.starts_with("#EXT-X-MEDIA-SEQUENCE")
            || line.starts_with("#EXT-X-PLAYLIST-TYPE")
    })
}

pub fn is_media(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| MEDIA_EXTS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

/// `h:mm:ss` / `m:ss`, native-style.
pub fn format_time(secs: f64) -> String {
    if !secs.is_finite() || secs < 0.0 {
        return "--:--".into();
    }
    let s = secs as u64;
    let (h, m, s) = (s / 3600, (s / 60) % 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

pub fn title_of(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("?")
        .to_owned()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            loop {
                let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir()
                    .join(format!("nova-player-{label}-{}-{id}", std::process::id()));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("create temp directory: {e}"),
                }
            }
        }

        fn media(&self, name: &str) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, b"media").unwrap();
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn time_format() {
        assert_eq!(format_time(0.0), "0:00");
        assert_eq!(format_time(65.0), "1:05");
        assert_eq!(format_time(3661.0), "1:01:01");
        assert_eq!(format_time(f64::NAN), "--:--");
    }

    #[test]
    fn time_format_edges() {
        assert_eq!(format_time(-1.0), "--:--");
        assert_eq!(format_time(f64::INFINITY), "--:--");
        assert_eq!(format_time(f64::NEG_INFINITY), "--:--");
        assert_eq!(format_time(59.999), "0:59");
        assert_eq!(format_time(86399.0), "23:59:59");
    }

    #[test]
    fn playlist_next_prev_wrap_and_dedup() {
        let temp = TempDir::new("navigation");
        let mut pl = Playlist::default();
        assert_eq!(pl.next_index(), None);
        assert_eq!(pl.prev_index(), None);

        let a = temp.media("a.mp4");
        let b = temp.media("b.mp4");
        pl.add(a.clone());
        pl.add(b.clone());
        pl.add(a.clone());
        assert_eq!(pl.items, vec![a.clone(), b.clone()]);
        assert_eq!(pl.next_index(), Some(1));
        assert_eq!(pl.prev_index(), Some(1)); // 0 wraps to last

        pl.index = 1;
        assert_eq!(pl.next_index(), Some(0)); // last wraps to first
        assert_eq!(pl.prev_index(), Some(0));
        assert_eq!(pl.current(), Some(&b));

        pl.retain_current(Path::new("missing.mp4"));
        assert_eq!(pl.index, 0);
        pl.retain_current(&a);
        assert_eq!(pl.index, 0);
    }

    #[cfg(windows)]
    #[test]
    fn windows_playlist_dedup_and_retain_are_case_insensitive() {
        let mut pl = Playlist::default();
        pl.add(PathBuf::from("Movie.MP4"));
        pl.add(PathBuf::from("movie.mp4"));
        assert_eq!(pl.items, vec![PathBuf::from("Movie.MP4")]);
        pl.items.push(PathBuf::from("other.mp4"));
        pl.retain_current(Path::new("OTHER.MP4"));
        assert_eq!(pl.index, 1);
    }

    #[test]
    fn navigation_skips_deleted_files_and_never_restarts_a_lone_survivor() {
        let temp = TempDir::new("missing");
        let a = temp.media("a.mp4");
        let b = temp.media("b.mp4");
        let c = temp.media("c.mp4");
        let mut pl = Playlist::default();
        for path in [&a, &b, &c] {
            pl.add(path.clone());
        }

        fs::remove_file(&b).unwrap();
        assert_eq!(pl.next_index(), Some(2));
        pl.index = 2;
        assert_eq!(pl.prev_index(), Some(0));

        fs::remove_file(&a).unwrap();
        assert_eq!(pl.next_index(), None);
        assert_eq!(pl.prev_index(), None);

        fs::remove_file(&c).unwrap();
        pl.index = 2;
        assert_eq!(pl.next_index(), None);
        assert_eq!(pl.prev_index(), None);

        let only = temp.media("only.mp4");
        let mut single = Playlist::default();
        single.add(only);
        assert_eq!(single.next_index(), None);
        assert_eq!(single.prev_index(), None);
    }

    #[test]
    fn removals_keep_the_selected_track_and_index_valid() {
        let temp = TempDir::new("remove");
        let a = temp.media("a.mp4");
        let b = temp.media("b.mp4");
        let c = temp.media("c.mp4");
        let mut pl = Playlist::default();
        for path in [&a, &b, &c] {
            pl.add(path.clone());
        }

        pl.index = 2;
        assert_eq!(pl.remove(0), Some(a));
        assert_eq!(pl.index, 1);
        assert_eq!(pl.current(), Some(&c));
        assert_eq!(pl.remove(1), Some(c));
        assert_eq!(pl.index, 0);
        assert_eq!(pl.current(), Some(&b));
        assert_eq!(pl.remove(0), Some(b));
        assert_eq!(pl.index, 0);
        assert_eq!(pl.current(), None);
        assert_eq!(pl.next_index(), None);
        assert_eq!(pl.prev_index(), None);
        assert_eq!(pl.remove(0), None);
    }

    #[test]
    fn invalid_index_is_safe_for_current_and_navigation() {
        let temp = TempDir::new("invalid-index");
        let mut pl = Playlist::default();
        pl.add(temp.media("a.mp4"));
        pl.add(temp.media("b.mp4"));
        pl.index = usize::MAX;
        assert_eq!(pl.current(), None);
        assert_eq!(pl.next_index(), Some(0));
        pl.retain_current(Path::new("missing.mp4"));
        assert_eq!(pl.index, 0);
    }

    #[test]
    fn folder_add_is_sorted_nonrecursive_and_reports_errors() {
        let temp = TempDir::new("folder");
        let b = temp.media("b.mp3");
        let a = temp.media("a.mkv");
        fs::write(temp.0.join("notes.txt"), b"not media").unwrap();
        fs::create_dir(temp.0.join("nested")).unwrap();
        fs::write(temp.0.join("nested/inside.mp4"), b"media").unwrap();

        let mut pl = Playlist::default();
        assert_eq!(pl.add_folder(&temp.0), Ok(2));
        assert_eq!(pl.items, vec![a.clone(), b.clone()]);
        assert_eq!(pl.add_folder(&temp.0), Ok(0));

        let error = pl.add_folder(&temp.0.join("missing")).unwrap_err();
        assert!(error.contains("missing") && error.contains("could not read folder"));
    }

    #[test]
    fn m3u_playlist_parses_relative_and_remote_entries() {
        let temp = TempDir::new("m3u");
        let list = temp.0.join("list.m3u");
        fs::write(
            &list,
            "\u{feff}#EXTM3U\n#EXTINF:-1,One\na.mp4\n# comment\nhttps://example.com/b.mkv\n\n",
        )
        .unwrap();
        let items = parse_m3u(&list).unwrap();
        assert_eq!(
            items,
            vec![
                temp.0.join("a.mp4"),
                PathBuf::from("https://example.com/b.mkv")
            ]
        );
        assert!(is_playlist(&list));
    }

    #[test]
    fn m3u_preserves_network_schemes_credentials_tokens_and_unc_paths() {
        let temp = TempDir::new("m3u-network");
        let list = temp.0.join("list.m3u");
        let network = [
            "HTTP://user:p%40ss@example.test/video.mp4?token=A%2Fb#frag",
            "HTTPS://example.test/video.mp4",
            "FTP://user:pass@example.test:2121/video.mp4",
            "FTPS://user:pass@example.test:990/video.mp4",
            "SFTP://user@example.test/video.mp4",
            "WEBDAV://user:pass@example.test/share/video.mp4?token=x",
            "WEBDAVS://example.test/share/video.mp4",
            "RTSP://user:pass@camera.test:554/live?token=x",
            "RTSPS://camera.test/live",
            "RTMP://media.test/live",
            "RTMPS://media.test/live",
            "RTP://239.0.0.1:5004",
            "UDP://239.0.0.1:5004",
            "SMB://user:secret@Server/Share/My%20Movie.mkv",
            r"\\Server\Share\Movie.mkv",
            "//Server/Share/Movie.mkv",
        ];
        fs::write(
            &list,
            format!("#EXTM3U\n{}\nrelative.mp4\n", network.join("\n")),
        )
        .unwrap();
        let mut expected: Vec<PathBuf> =
            network.iter().map(|entry| PathBuf::from(*entry)).collect();
        expected.push(temp.0.join("relative.mp4"));
        assert_eq!(parse_m3u(&list).unwrap(), expected);
    }

    #[test]
    fn legacy_single_byte_playlist_keeps_accented_paths() {
        let temp = TempDir::new("m3u-ansi");
        let list = temp.0.join("list.m3u");
        fs::write(&list, b"#EXTM3U\ncaf\xe9.mp4\n").unwrap();
        let items = parse_m3u(&list).unwrap();
        assert_eq!(items, vec![temp.0.join("caf\u{e9}.mp4")]);
    }

    #[test]
    fn hls_media_manifest_is_not_treated_as_a_playlist() {
        let temp = TempDir::new("hls");
        let list = temp.0.join("live.m3u8");
        fs::write(
            &list,
            "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\nseg1.ts\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        assert!(is_hls_manifest(&fs::read_to_string(&list).unwrap()));
        assert!(parse_m3u(&list).is_err());
    }

    #[test]
    fn is_media_is_case_insensitive() {
        assert!(is_media(Path::new("movie.MKV")));
        assert!(is_media(Path::new("song.Mp3")));
        assert!(!is_media(Path::new("movie.mkv.bak")));
        assert!(!is_media(Path::new("notes.txt")));
    }

    #[cfg(windows)]
    #[test]
    fn windows_paths_dedupe_across_case_slashes_unc_and_verbatim() {
        let drive = PathBuf::from(r"C:\Media\Movie.MP4");
        let unc = PathBuf::from(r"\\Server\Share\Movie.MP4");
        let verbatim = PathBuf::from(r"\\?\C:\Media\MOVIE.mp4");
        assert!(is_media(&unc));
        let mut pl = Playlist::default();
        pl.add(drive.clone());
        pl.add(PathBuf::from("c:/media/./movie.mp4"));
        pl.add(unc.clone());
        pl.add(PathBuf::from(r"\\server\share\movie.mp4"));
        pl.add(verbatim.clone());
        pl.add(PathBuf::from(r"\\?\c:\media\movie.MP4"));
        assert_eq!(pl.items, vec![drive, unc, verbatim]);

        pl.retain_current(Path::new(r"\\SERVER\SHARE\movie.MP4"));
        assert_eq!(pl.index, 1);
        pl.retain_current(Path::new(r"\\?\c:\media\movie.mp4"));
        assert_eq!(pl.index, 2);
    }

    #[test]
    fn folder_add_orders_case_insensitively() {
        let temp = TempDir::new("folder-order");
        let upper = temp.media("B.mp4");
        let lower = temp.media("a.mkv");
        let mut pl = Playlist::default();
        assert_eq!(pl.add_folder(&temp.0), Ok(2));
        assert_eq!(pl.items, vec![lower, upper]);
    }
}

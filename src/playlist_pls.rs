//! UI-free PLS playlist import/export.
//!
//! Mirrors [`crate::playlist_io`]: bounded reads, network-URL preservation,
//! local path resolution against the playlist directory, `path_key` dedupe and
//! atomic temp+rename writes. No GUI or network access happens here.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::player::path_key;
use crate::playlist_io::{MAX_ENTRIES, MAX_FILE_BYTES, MAX_LINE_BYTES};
use crate::probe::classify_source;

const MAX_TITLE_BYTES: usize = 1024;
const MAX_LENGTH_SECS: i64 = 86_400 * 30;
const DETECT_PREFIX_BYTES: u64 = 64 * 1024;

/// One PLS entry. `location` is a local path or a network URL; `duration` is
/// integer seconds, with `-1` meaning unknown.
#[derive(Debug, Clone, PartialEq)]
pub struct PlsEntry {
    pub location: PathBuf,
    pub title: String,
    pub duration: i64,
}

/// Read a PLS file into entries in `FileN` order, skipping gaps and duplicates.
pub fn parse_pls(path: &Path) -> Result<Vec<PlsEntry>, String> {
    let bytes = read_limited(path)?;
    check_line_lengths(&bytes, path)?;
    // A UTF-8 BOM is handled on the raw bytes so the Latin-1 fallback sees it too.
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
    let text = decode(bytes);
    if !has_playlist_section(&text) {
        return Err(format!("{}: not a PLS playlist", path.display()));
    }

    let mut files: BTreeMap<usize, String> = BTreeMap::new();
    let mut titles: BTreeMap<usize, String> = BTreeMap::new();
    let mut lengths: BTreeMap<usize, i64> = BTreeMap::new();

    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.eq_ignore_ascii_case("[playlist]") {
            continue;
        }
        let Some((raw_key, value)) = line.split_once('=') else {
            continue;
        };
        let key = raw_key.trim();
        let value = value.trim();
        if key.eq_ignore_ascii_case("numberofentries") {
            let count: usize = value
                .parse()
                .map_err(|_| format!("malformed PLS NumberOfEntries {value:?}"))?;
            if count > MAX_ENTRIES {
                return Err(format!("PLS has {count} entries (limit {MAX_ENTRIES})"));
            }
            continue;
        }
        let Some((kind, index)) = parse_key(key)? else {
            continue;
        };
        match kind {
            "file" => {
                if value.is_empty() {
                    files.remove(&index);
                } else {
                    files.insert(index, value.to_owned());
                }
            }
            "title" => {
                titles.insert(index, value.to_owned());
            }
            "length" => {
                lengths.insert(index, parse_length(value)?);
            }
            _ => unreachable!("parse_key only returns file/title/length"),
        }
    }

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut seen = HashSet::new();
    let mut entries = Vec::with_capacity(files.len());
    for (index, file) in files {
        let location = resolve(&file, parent);
        if !seen.insert(path_key(&location)) {
            continue;
        }
        entries.push(PlsEntry {
            location,
            title: titles.get(&index).cloned().unwrap_or_default(),
            duration: lengths.get(&index).copied().unwrap_or(-1),
        });
    }
    if entries.is_empty() {
        return Err(format!("{}: playlist has no entries", path.display()));
    }
    Ok(entries)
}

/// Read a PLS file into media locations only, for queue integration.
pub fn import_pls(path: &Path) -> Result<Vec<PathBuf>, String> {
    Ok(parse_pls(path)?
        .into_iter()
        .map(|entry| entry.location)
        .collect())
}

/// Write PLS entries in input order with compact `1..=N` numbering. Files
/// under `path`'s parent are written relative to it; everything else,
/// including URLs, is written verbatim.
pub fn export_pls(path: &Path, entries: &[PlsEntry]) -> Result<(), String> {
    if entries.len() > MAX_ENTRIES {
        return Err(format!(
            "playlist has {} entries (limit {MAX_ENTRIES})",
            entries.len()
        ));
    }
    let base = path.parent().unwrap_or_else(|| Path::new("."));
    let mut seen = HashSet::new();
    let mut kept: Vec<(&PlsEntry, String)> = Vec::with_capacity(entries.len());
    for entry in entries {
        if !seen.insert(path_key(&entry.location)) {
            continue;
        }
        let location = location_text(&entry.location, base)?;
        check_line(&location)?;
        kept.push((entry, location));
    }

    let mut text = String::from("[playlist]\nVersion=2\n");
    text.push_str(&format!("NumberOfEntries={}\n", kept.len()));
    for (offset, (entry, location)) in kept.iter().enumerate() {
        let number = offset + 1;
        let sanitized = sanitize_title(&entry.title);
        let title = truncate_utf8(&sanitized, MAX_TITLE_BYTES);
        let length = entry.duration.clamp(-1, MAX_LENGTH_SECS);
        for line in [
            format!("File{number}={location}"),
            format!("Title{number}={title}"),
            format!("Length{number}={length}"),
        ] {
            check_line(&line)?;
            text.push_str(&line);
            text.push('\n');
        }
    }
    write_atomic(path, text.as_bytes())
}

/// True when `path` has a `.pls` extension (case-insensitive).
pub fn is_pls(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("pls"))
}

/// True when text has a `[playlist]` section and at least one `FileN` key.
pub fn is_pls_content(text: &str) -> bool {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut section = false;
    let mut file = false;
    for line in text.lines() {
        let line = line.trim();
        if line.eq_ignore_ascii_case("[playlist]") {
            section = true;
        } else if let Some((key, _)) = line.split_once('=') {
            file |= matches!(parse_key(key.trim()), Ok(Some(("file", _))));
        }
    }
    section && file
}

/// Extension or bounded content sniff, for import detection without touching `player.rs`.
pub fn detect_pls(path: &Path) -> bool {
    if is_pls(path) {
        return true;
    }
    let Ok(file) = File::open(path) else {
        return false;
    };
    let mut bytes = Vec::new();
    if file
        .take(DETECT_PREFIX_BYTES)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return false;
    }
    is_pls_content(&decode(&bytes))
}

fn parse_key(key: &str) -> Result<Option<(&'static str, usize)>, String> {
    let lower = key.to_ascii_lowercase();
    for kind in ["file", "title", "length"] {
        if let Some(suffix) = lower.strip_prefix(kind) {
            let index: usize = suffix
                .parse()
                .map_err(|_| format!("malformed PLS key {key:?}"))?;
            if index == 0 || index > MAX_ENTRIES {
                return Err(format!("PLS key index out of range: {key:?}"));
            }
            return Ok(Some((kind, index)));
        }
    }
    Ok(None)
}

fn parse_length(value: &str) -> Result<i64, String> {
    let length: i64 = value
        .parse()
        .map_err(|_| format!("malformed PLS Length {value:?}"))?;
    if !(-1..=MAX_LENGTH_SECS).contains(&length) {
        return Err(format!("PLS Length {length} out of range"));
    }
    Ok(length)
}

fn has_playlist_section(text: &str) -> bool {
    text.lines()
        .any(|line| line.trim().eq_ignore_ascii_case("[playlist]"))
}

fn decode(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        // Same byte-preserving fallback as `player::parse_m3u`.
        Err(_) => bytes.iter().map(|&byte| byte as char).collect(),
    }
}

fn resolve(file: &str, parent: &Path) -> PathBuf {
    let candidate = Path::new(file);
    if classify_source(candidate).is_remote() || candidate.is_absolute() {
        candidate.to_owned()
    } else {
        parent.join(candidate)
    }
}

fn location_text(location: &Path, base: &Path) -> Result<String, String> {
    let raw = location.to_string_lossy();
    // Any network source (including UNC) stays verbatim; local paths may be relativized.
    if classify_source(location).is_remote() {
        return Ok(raw.into_owned());
    }
    let relative = if location.is_absolute() {
        location.strip_prefix(base).unwrap_or(location)
    } else {
        location
    };
    let text = relative.to_string_lossy();
    if text.is_empty() {
        return Err("empty playlist entry".into());
    }
    Ok(text.replace('\\', "/"))
}

fn sanitize_title(title: &str) -> String {
    title
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn check_line(line: &str) -> Result<(), String> {
    if line.len() > MAX_LINE_BYTES {
        return Err(format!(
            "playlist line is {} bytes (limit {MAX_LINE_BYTES})",
            line.len()
        ));
    }
    if line.chars().any(char::is_control) {
        return Err("playlist line contains a control character".into());
    }
    Ok(())
}

fn check_line_lengths(bytes: &[u8], path: &Path) -> Result<(), String> {
    for line in bytes.split(|&byte| byte == b'\n') {
        if line.len() > MAX_LINE_BYTES {
            return Err(format!(
                "{}: playlist line is {} bytes (limit {MAX_LINE_BYTES})",
                path.display(),
                line.len()
            ));
        }
    }
    Ok(())
}

// shortcut: read_limited and write_atomic mirror playlist_io so this module stays self-contained; share them if either grows.
fn read_limited(path: &Path) -> Result<Vec<u8>, String> {
    let file = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(format!(
            "{}: file is larger than {MAX_FILE_BYTES} bytes",
            path.display()
        ));
    }
    Ok(bytes)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create directory {}: {e}", parent.display()))?;
    }
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(
        ".tmp-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let tmp = path.with_file_name(name);
    let result = (|| -> Result<(), String> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| format!("open temp file {}: {e}", tmp.display()))?;
        file.write_all(bytes)
            .map_err(|e| format!("write temp file: {e}"))?;
        file.sync_all()
            .map_err(|e| format!("flush temp file: {e}"))?;
        drop(file);
        fs::rename(&tmp, path).map_err(|e| format!("replace {}: {e}", path.display()))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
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
                    "nova-playlist-pls-{label}-{}-{id}",
                    std::process::id()
                ));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("create temp directory: {e}"),
                }
            }
        }

        fn file(&self, name: &str) -> PathBuf {
            let path = self.0.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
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
    fn pls_roundtrips_relative_remote_and_unicode_entries() {
        let temp = TempDir::new("roundtrip");
        let outside = TempDir::new("outside");
        let list = temp.0.join("list.pls");
        let inside = temp.file("a.mp4");
        let nested = temp.file("sub/b.mp4");
        let external = outside.file("out.mkv");
        let url = PathBuf::from("https://example.com/stream.mkv?token=A%2Fb");
        let entries = vec![
            PlsEntry {
                location: inside.clone(),
                title: "Café ☕ — Épisode 1".into(),
                duration: 12,
            },
            PlsEntry {
                location: nested.clone(),
                title: "Nested".into(),
                duration: -1,
            },
            PlsEntry {
                location: external.clone(),
                title: "Outside".into(),
                duration: 90,
            },
            PlsEntry {
                location: url.clone(),
                title: "Remote".into(),
                duration: 3,
            },
        ];

        export_pls(&list, &entries).unwrap();
        let text = fs::read_to_string(&list).unwrap();
        assert!(text.starts_with("[playlist]\n"));
        assert!(text.contains("NumberOfEntries=4\n"));
        assert!(text.contains("File1=a.mp4\nTitle1=Café ☕ — Épisode 1\nLength1=12\n"));
        assert!(text.contains("File2=sub/b.mp4\n"));
        assert!(text.contains("Length2=-1\n"));
        assert!(text.contains(&external.to_string_lossy().replace('\\', "/")));
        assert!(text.contains("https://example.com/stream.mkv?token=A%2Fb\n"));
        assert_eq!(parse_pls(&list).unwrap(), entries);
        assert_eq!(
            import_pls(&list).unwrap(),
            vec![inside, nested, external, url]
        );
    }

    #[test]
    fn parse_handles_case_gaps_crlf_bom_and_latin1() {
        let temp = TempDir::new("gaps");
        let list = temp.0.join("list.pls");
        let mut raw = b"\xef\xbb\xbf[PLAYLIST]\r\nNumberOfEntries=3\r\nFILE1=a.mp4\r\nTITLE1=One\r\nLENGTH1=5\r\nfile3=caf".to_vec();
        raw.push(0xe9); // Latin-1 accented byte, not valid UTF-8.
        raw.extend_from_slice(b".mp4\r\ntitle3=Trois\r\nlength3=7\r\n");
        fs::write(&list, raw).unwrap();
        let entries = parse_pls(&list).unwrap();
        assert_eq!(
            entries,
            vec![
                PlsEntry {
                    location: temp.0.join("a.mp4"),
                    title: "One".into(),
                    duration: 5,
                },
                PlsEntry {
                    location: temp.0.join("caf\u{e9}.mp4"),
                    title: "Trois".into(),
                    duration: 7,
                },
            ]
        );
        // Missing File2 is a gap, not a phantom entry.
        assert!(!entries.iter().any(|entry| entry.title == "Two"));
    }

    #[test]
    fn duplicates_are_dropped_and_export_numbering_stays_compact() {
        let temp = TempDir::new("dupes");
        let list = temp.0.join("out.pls");
        let a = temp.file("A.MP4");
        let b = temp.file("b.mp4");
        let source = temp.0.join("in.pls");
        fs::write(
            &source,
            format!(
                "[playlist]\nNumberOfEntries=4\nFile1={}\nFile2=a.mp4\nFile3=https://example.test/x\nFile4=https://EXAMPLE.test/x\n",
                a.to_string_lossy()
            ),
        )
        .unwrap();
        let entries = parse_pls(&source).unwrap();
        #[cfg(windows)]
        assert_eq!(
            entries
                .iter()
                .map(|entry| &entry.location)
                .collect::<Vec<_>>(),
            vec![&a, &PathBuf::from("https://example.test/x")]
        );

        let mut with_duplicate = vec![
            PlsEntry {
                location: a.clone(),
                title: "first".into(),
                duration: 1,
            },
            PlsEntry {
                location: a.clone(),
                title: "second".into(),
                duration: 2,
            },
        ];
        #[cfg(windows)]
        with_duplicate.push(PlsEntry {
            location: temp.0.join("a.mp4"),
            title: "case variant".into(),
            duration: 3,
        });
        with_duplicate.push(PlsEntry {
            location: b.clone(),
            title: "B".into(),
            duration: 4,
        });
        export_pls(&list, &with_duplicate).unwrap();
        let text = fs::read_to_string(&list).unwrap();
        assert!(text.contains("NumberOfEntries=2\n"));
        assert!(text.contains("File1="));
        assert!(text.contains("File2=b.mp4\n"));
        assert!(!text.contains("File3="), "{text}");
    }

    #[test]
    fn malformed_values_and_missing_sections_are_rejected() {
        let temp = TempDir::new("bad");
        let list = temp.0.join("bad.pls");
        for text in [
            "File1=a.mp4\n",
            "[playlist]\nFileX=a.mp4\n",
            "[playlist]\nFile0=a.mp4\n",
            "[playlist]\nFile1=a.mp4\nLength1=abc\n",
            "[playlist]\nFile1=a.mp4\nLength1=-2\n",
            "[playlist]\nFile1=a.mp4\nLength1=99999999\n",
            "[playlist]\nNumberOfEntries=x\nFile1=a.mp4\n",
            "[playlist]\n",
            "[playlist]\nFile1=\n",
        ] {
            fs::write(&list, text).unwrap();
            assert!(parse_pls(&list).is_err(), "accepted {text:?}");
        }
    }

    #[test]
    fn bounds_are_enforced() {
        let temp = TempDir::new("bounds");
        let list = temp.0.join("bounds.pls");
        let long_line = "a".repeat(MAX_LINE_BYTES + 1);
        fs::write(&list, format!("[playlist]\nFile1={long_line}\n")).unwrap();
        assert!(parse_pls(&list).is_err());

        fs::write(&list, vec![b'x'; MAX_FILE_BYTES as usize + 1]).unwrap();
        assert!(parse_pls(&list).is_err());

        let mut text = String::from("[playlist]\nNumberOfEntries=1\n");
        for index in 1..=MAX_ENTRIES + 1 {
            text.push_str(&format!("File{index}=f{index}.mp4\n"));
        }
        fs::write(&list, text).unwrap();
        assert!(parse_pls(&list).is_err());

        let entry = PlsEntry {
            location: PathBuf::from("a.mp4"),
            title: "a".into(),
            duration: 1,
        };
        assert!(export_pls(&list, &vec![entry; MAX_ENTRIES + 1]).is_err());
    }

    #[test]
    fn export_sanitizes_titles_and_truncates_utf8() {
        let temp = TempDir::new("sanitize");
        let list = temp.0.join("out.pls");
        let a = temp.file("a.mp4");
        let long = "é".repeat(MAX_TITLE_BYTES);
        export_pls(
            &list,
            &[PlsEntry {
                location: a,
                title: format!("Café\nsecond\r\u{7}line  part—{long}"),
                duration: i64::MAX,
            }],
        )
        .unwrap();
        let text = fs::read_to_string(&list).unwrap();
        assert!(text.contains("Title1=Café second line part—"), "{text}");
        assert!(text.contains(&format!("Length1={}", MAX_LENGTH_SECS)));
        for line in text.lines() {
            assert!(!line.chars().any(char::is_control), "{line:?}");
        }
        assert!(parse_pls(&list).is_ok());
    }

    #[test]
    fn export_atomically_replaces_existing_file_without_temp_leftovers() {
        let temp = TempDir::new("atomic");
        let list = temp.0.join("nested/list.pls");
        let a = temp.file("a.mp4");
        export_pls(
            &list,
            &[PlsEntry {
                location: a.clone(),
                title: "first".into(),
                duration: 1,
            }],
        )
        .unwrap();
        assert!(fs::read_to_string(&list).unwrap().contains("Title1=first"));

        export_pls(
            &list,
            &[PlsEntry {
                location: a,
                title: "second".into(),
                duration: 2,
            }],
        )
        .unwrap();
        let text = fs::read_to_string(&list).unwrap();
        assert!(text.contains("Title1=second"));
        assert!(!text.contains("first"));
        let leftovers: Vec<_> = fs::read_dir(temp.0.join("nested"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn detection_helpers_check_extension_and_content() {
        assert!(is_pls(Path::new("list.PLS")));
        assert!(is_pls(Path::new("list.pls")));
        assert!(!is_pls(Path::new("list.m3u")));
        assert!(is_pls_content("[Playlist]\r\nFile1=a.mp4\r\n"));
        assert!(is_pls_content("\u{feff}[playlist]\nFile1=a.mp4\n"));
        assert!(!is_pls_content("[playlist]\n"));
        assert!(!is_pls_content("#EXTM3U\na.mp4\n"));

        let temp = TempDir::new("detect");
        let sniffed = temp.0.join("playlist.txt");
        fs::write(&sniffed, "[playlist]\nNumberOfEntries=1\nFile1=a.mp4\n").unwrap();
        assert!(detect_pls(&sniffed));
        let other = temp.0.join("other.txt");
        fs::write(&other, "not a playlist").unwrap();
        assert!(!detect_pls(&other));
        assert!(!detect_pls(&temp.0.join("missing.pls.txt")));
    }
}

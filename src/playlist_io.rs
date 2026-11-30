//! UI-free playlist serialization: M3U8 lists and JSON queue snapshots.
//!
//! Reading M3U/M3U8 still delegates to [`crate::player::parse_m3u`]; this module
//! adds bounds, dedupe and atomic writing so callers never handle raw file I/O.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::player::{self, path_key};

/// Queue JSON schema. Anything else is rejected on import.
pub const QUEUE_VERSION: u32 = 1;
/// Hard cap on entries in either format.
pub const MAX_ENTRIES: usize = 10_000;
/// Hard cap on a single M3U8 line, in bytes.
pub const MAX_LINE_BYTES: usize = 8 * 1024;
/// Hard cap on a queue item string, in bytes.
pub const MAX_ITEM_BYTES: usize = 8 * 1024;
/// Hard cap on an input file, in bytes.
pub const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_TITLE_BYTES: usize = 1024;
const MAX_POSITION_SECS: f64 = 86_400.0 * 30.0;
const MIN_SPEED: f32 = 0.01;
const MAX_SPEED: f32 = 100.0;

/// One playlist entry. `location` is a local path or an `http(s)://` URL.
#[derive(Debug, Clone, PartialEq)]
pub struct M3uEntry {
    pub location: PathBuf,
    pub title: String,
    /// Seconds; negative or non-finite values are written as unknown (`-1`).
    pub duration: f64,
}

/// Session state needed to restore a queue after a restart.
#[derive(Debug, Clone, PartialEq)]
pub struct QueueSnapshot {
    pub items: Vec<PathBuf>,
    pub current_index: usize,
    pub position: f64,
    pub speed: f32,
}

impl QueueSnapshot {
    pub fn new(items: Vec<PathBuf>, current_index: usize, position: f64, speed: f32) -> Self {
        Self {
            items,
            current_index,
            position,
            speed,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct QueueFile {
    version: u32,
    items: Vec<String>,
    current_index: usize,
    position: f64,
    speed: f32,
}

/// Write an M3U8 playlist in input order. Files under `path`'s parent are
/// written relative to it; everything else (including URLs) is written as-is.
pub fn export_m3u8(path: &Path, entries: &[M3uEntry]) -> Result<(), String> {
    if entries.len() > MAX_ENTRIES {
        return Err(format!(
            "playlist has {} entries (limit {MAX_ENTRIES})",
            entries.len()
        ));
    }
    let base = path.parent().unwrap_or_else(|| Path::new("."));
    let mut seen = HashSet::new();
    let mut text = String::from("#EXTM3U\n");
    for entry in entries {
        if !seen.insert(path_key(&entry.location)) {
            continue;
        }
        let location = location_text(&entry.location, base)?;
        check_line(&location)?;
        let title = sanitize_title(&entry.title);
        let info = format!(
            "#EXTINF:{},{}",
            duration_text(entry.duration),
            truncate_utf8(&title, MAX_TITLE_BYTES)
        );
        check_line(&info)?;
        text.push_str(&info);
        text.push('\n');
        text.push_str(&location);
        text.push('\n');
    }
    write_atomic(path, text.as_bytes())
}

/// Read an M3U/M3U8 playlist, keeping network URLs and resolving local paths
/// exactly as [`crate::player::parse_m3u`] does.
pub fn import_m3u(path: &Path) -> Result<Vec<PathBuf>, String> {
    check_m3u_limits(&read_limited(path)?)?;
    let mut seen = HashSet::new();
    Ok(player::parse_m3u(path)?
        .into_iter()
        .filter(|item| seen.insert(path_key(item)))
        .collect())
}

/// Write a versioned queue snapshot as JSON.
pub fn export_queue(path: &Path, snapshot: &QueueSnapshot) -> Result<(), String> {
    let file = QueueFile {
        version: QUEUE_VERSION,
        items: snapshot
            .items
            .iter()
            .map(|item| item.to_string_lossy().into_owned())
            .collect(),
        current_index: snapshot.current_index,
        position: snapshot.position,
        speed: snapshot.speed,
    };
    validate(&file)?;
    let json = serde_json::to_string_pretty(&file).map_err(|e| format!("serialize queue: {e}"))?;
    write_atomic(path, json.as_bytes())
}

/// Read a queue snapshot, rejecting unknown versions and invalid values.
/// Duplicate entries are dropped and the current index is remapped.
pub fn import_queue(path: &Path) -> Result<QueueSnapshot, String> {
    let bytes = read_limited(path)?;
    let file: QueueFile = serde_json::from_slice(&bytes)
        .map_err(|e| format!("{}: invalid queue JSON: {e}", path.display()))?;
    validate(&file)?;

    let mut seen = HashSet::new();
    let mut items = Vec::with_capacity(file.items.len());
    let mut current = None;
    for (index, raw) in file.items.iter().enumerate() {
        let item = PathBuf::from(raw);
        if !seen.insert(path_key(&item)) {
            continue;
        }
        if index == file.current_index {
            current = Some(items.len());
        }
        items.push(item);
    }
    let current_index = current.unwrap_or(0).min(items.len().saturating_sub(1));
    Ok(QueueSnapshot {
        items,
        current_index,
        position: file.position,
        speed: file.speed,
    })
}

fn validate(file: &QueueFile) -> Result<(), String> {
    if file.version != QUEUE_VERSION {
        return Err(format!(
            "unsupported queue version {} (expected {QUEUE_VERSION})",
            file.version
        ));
    }
    if file.items.len() > MAX_ENTRIES {
        return Err(format!(
            "queue has {} items (limit {MAX_ENTRIES})",
            file.items.len()
        ));
    }
    for item in &file.items {
        if item.trim().is_empty() {
            return Err("queue has an empty item".into());
        }
        if item.len() > MAX_ITEM_BYTES {
            return Err(format!(
                "queue item is {} bytes (limit {MAX_ITEM_BYTES})",
                item.len()
            ));
        }
    }
    if !file.position.is_finite() || !(0.0..=MAX_POSITION_SECS).contains(&file.position) {
        return Err(format!("invalid queue position {}", file.position));
    }
    if !file.speed.is_finite() || !(MIN_SPEED..=MAX_SPEED).contains(&file.speed) {
        return Err(format!("invalid queue speed {}", file.speed));
    }
    Ok(())
}

fn check_m3u_limits(bytes: &[u8]) -> Result<(), String> {
    let mut entries = 0usize;
    for line in bytes.split(|&byte| byte == b'\n') {
        if line.len() > MAX_LINE_BYTES {
            return Err(format!(
                "playlist line is {} bytes (limit {MAX_LINE_BYTES})",
                line.len()
            ));
        }
        let line = trim_ascii(line);
        if !line.is_empty() && line[0] != b'#' {
            entries += 1;
            if entries > MAX_ENTRIES {
                return Err(format!("playlist has more than {MAX_ENTRIES} entries"));
            }
        }
    }
    Ok(())
}

fn trim_ascii(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|byte| !byte.is_ascii_whitespace())
        .map_or(start, |index| index + 1);
    &bytes[start..end]
}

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

fn location_text(location: &Path, base: &Path) -> Result<String, String> {
    let raw = location.to_string_lossy();
    // Only http(s) survives `parse_m3u` as a URL; match its detection exactly.
    let lower = raw.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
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

fn duration_text(duration: f64) -> String {
    let seconds = if duration.is_finite() && duration >= 0.0 {
        duration
    } else {
        -1.0
    };
    if seconds.fract() == 0.0 {
        format!("{seconds:.0}")
    } else {
        format!("{seconds:.3}")
    }
}

fn sanitize_title(title: &str) -> String {
    title
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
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
                    "nova-playlist-io-{label}-{}-{id}",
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
    fn m3u8_roundtrips_relative_absolute_and_remote_entries() {
        let temp = TempDir::new("roundtrip");
        let outside = TempDir::new("outside");
        let list = temp.0.join("list.m3u8");
        let inside = temp.file("a.mp4");
        let nested = temp.file("sub/b.mp4");
        let external = outside.file("out.mkv");
        let url = PathBuf::from("https://example.com/stream.mkv");
        let entries = vec![
            M3uEntry {
                location: inside.clone(),
                title: "Inside".into(),
                duration: 12.5,
            },
            M3uEntry {
                location: nested.clone(),
                title: "Nested".into(),
                duration: -1.0,
            },
            M3uEntry {
                location: external.clone(),
                title: "Outside".into(),
                duration: 90.0,
            },
            M3uEntry {
                location: url.clone(),
                title: "Remote".into(),
                duration: 3.0,
            },
        ];

        export_m3u8(&list, &entries).unwrap();
        let text = fs::read_to_string(&list).unwrap();
        assert!(text.starts_with("#EXTM3U\n"));
        assert!(text.contains("#EXTINF:12.500,Inside\na.mp4\n"));
        assert!(text.contains("#EXTINF:-1,Nested\nsub/b.mp4\n"));
        assert!(text.contains(&external.to_string_lossy().replace('\\', "/")));
        assert!(text.contains("https://example.com/stream.mkv\n"));
        assert_eq!(
            import_m3u(&list).unwrap(),
            vec![inside, nested, external, url]
        );
    }

    #[test]
    fn titles_are_sanitized_and_entries_are_deduped() {
        let temp = TempDir::new("sanitize");
        let list = temp.0.join("list.m3u8");
        let a = temp.file("A.MP4");
        let b = temp.file("b.mp4");
        let mut entries = vec![
            M3uEntry {
                location: a.clone(),
                title: "Café ☕\nsecond\r\u{7}line, part".into(),
                duration: 1.0,
            },
            M3uEntry {
                location: a.clone(),
                title: "duplicate".into(),
                duration: 2.0,
            },
        ];
        #[cfg(windows)]
        entries.push(M3uEntry {
            location: temp.0.join("a.mp4"),
            title: "case variant".into(),
            duration: 3.0,
        });
        entries.push(M3uEntry {
            location: b.clone(),
            title: "B".into(),
            duration: 4.0,
        });

        export_m3u8(&list, &entries).unwrap();
        let text = fs::read_to_string(&list).unwrap();
        assert!(text.contains("Café ☕ second line, part"), "{text}");
        assert_eq!(text.matches("A.MP4").count(), 1, "{text}");
        for line in text.lines() {
            assert!(!line.chars().any(char::is_control), "{line:?}");
        }
        assert_eq!(import_m3u(&list).unwrap(), vec![a, b]);
    }

    #[test]
    fn writes_replace_existing_files_and_leave_no_temp_files() {
        let temp = TempDir::new("atomic");
        let list = temp.0.join("list.m3u8");
        let queue_path = temp.0.join("queue.json");
        let a = temp.file("a.mp4");
        let long_title = "x".repeat(MAX_TITLE_BYTES);

        export_m3u8(
            &list,
            &[M3uEntry {
                location: a.clone(),
                title: long_title,
                duration: 10_000.0,
            }],
        )
        .unwrap();
        export_queue(
            &queue_path,
            &QueueSnapshot::new(vec![a.clone()], 0, 99.0, 1.5),
        )
        .unwrap();

        export_m3u8(&list, &[]).unwrap();
        export_queue(&queue_path, &QueueSnapshot::new(vec![], 0, 0.0, 1.0)).unwrap();

        assert_eq!(fs::read_to_string(&list).unwrap(), "#EXTM3U\n");
        assert_eq!(
            import_queue(&queue_path).unwrap(),
            QueueSnapshot::new(vec![], 0, 0.0, 1.0)
        );
        let leftovers: Vec<_> = fs::read_dir(&temp.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn malformed_and_oversized_playlists_are_rejected() {
        let temp = TempDir::new("bad");
        let list = temp.0.join("bad.m3u8");

        fs::write(&list, "# not a playlist\na.mp4\n").unwrap();
        assert!(import_m3u(&list).is_err());
        fs::write(&list, "#EXTM3U\n#EXT-X-TARGETDURATION:6\na.ts\n").unwrap();
        assert!(import_m3u(&list).is_err());

        let long_line = "a".repeat(MAX_LINE_BYTES + 1);
        fs::write(&list, format!("#EXTM3U\n{long_line}\n")).unwrap();
        assert!(import_m3u(&list).is_err());

        let many = "#EXTM3U\n".to_string() + &"a.mp4\n".repeat(MAX_ENTRIES + 1);
        fs::write(&list, many).unwrap();
        assert!(import_m3u(&list).is_err());

        fs::write(&list, vec![b'#'; MAX_FILE_BYTES as usize + 1]).unwrap();
        assert!(import_m3u(&list).is_err());

        let entry = M3uEntry {
            location: PathBuf::from("a.mp4"),
            title: "a".into(),
            duration: 1.0,
        };
        assert!(export_m3u8(&list, &vec![entry; MAX_ENTRIES + 1]).is_err());
    }

    #[test]
    fn queue_json_roundtrips_and_rejects_bad_versions_and_corruption() {
        let temp = TempDir::new("queue");
        let path = temp.0.join("queue.json");
        let snapshot = QueueSnapshot::new(
            vec![
                PathBuf::from(r"C:\Media\a.mkv"),
                PathBuf::from("https://example.com/live.mkv"),
            ],
            1,
            42.5,
            1.25,
        );

        export_queue(&path, &snapshot).unwrap();
        assert_eq!(import_queue(&path).unwrap(), snapshot);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"version\": 1"));

        let mut value: serde_json::Value = serde_json::from_str(&text).unwrap();
        value["version"] = serde_json::json!(2);
        fs::write(&path, value.to_string()).unwrap();
        let error = import_queue(&path).unwrap_err();
        assert!(error.contains("version"), "{error}");

        fs::write(&path, "{ not json").unwrap();
        assert!(import_queue(&path).is_err());
        fs::write(
            &path,
            r#"{"version":1,"items":["a.mp4"],"current_index":0,"position":-1.0,"speed":1.0}"#,
        )
        .unwrap();
        assert!(import_queue(&path).is_err());
        fs::write(
            &path,
            r#"{"version":1,"items":["a.mp4"],"current_index":0,"position":0.0,"speed":0.0}"#,
        )
        .unwrap();
        assert!(import_queue(&path).is_err());
        fs::write(
            &path,
            r#"{"version":1,"items":[],"current_index":0,"position":0.0}"#,
        )
        .unwrap();
        assert!(import_queue(&path).is_err());
    }

    #[test]
    fn queue_import_dedupes_and_clamps_index() {
        let temp = TempDir::new("queue-dedupe");
        let path = temp.0.join("queue.json");
        fs::write(
            &path,
            r#"{"version":1,"items":["a.mp4","A.MP4","b.mp4"],"current_index":2,"position":0.0,"speed":1.0}"#,
        )
        .unwrap();
        let queue = import_queue(&path).unwrap();
        #[cfg(windows)]
        {
            assert_eq!(
                queue.items,
                vec![PathBuf::from("a.mp4"), PathBuf::from("b.mp4")]
            );
            assert_eq!(queue.current_index, 1);
        }

        fs::write(
            &path,
            r#"{"version":1,"items":["a.mp4"],"current_index":99,"position":0.0,"speed":1.0}"#,
        )
        .unwrap();
        assert_eq!(import_queue(&path).unwrap().current_index, 0);
    }

    #[test]
    fn queue_bounds_are_enforced() {
        let temp = TempDir::new("queue-bounds");
        let path = temp.0.join("queue.json");
        let long_item = vec!["a".repeat(MAX_ITEM_BYTES + 1)];
        fs::write(
            &path,
            serde_json::json!({
                "version": 1,
                "items": long_item,
                "current_index": 0,
                "position": 0.0,
                "speed": 1.0,
            })
            .to_string(),
        )
        .unwrap();
        assert!(import_queue(&path).is_err());

        let many: Vec<String> = (0..=MAX_ENTRIES).map(|i| format!("f{i}.mp4")).collect();
        fs::write(
            &path,
            serde_json::json!({
                "version": 1,
                "items": many,
                "current_index": 0,
                "position": 0.0,
                "speed": 1.0,
            })
            .to_string(),
        )
        .unwrap();
        assert!(import_queue(&path).is_err());

        assert!(export_queue(
            &path,
            &QueueSnapshot::new(vec![PathBuf::from("a.mp4")], 0, 0.0, f32::NAN)
        )
        .is_err());
    }
}

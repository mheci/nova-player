//! Sidecar subtitle loading and rendering data. Supports SubRip (.srt) and WebVTT (.vtt).
//! Embedded subtitles and ASS styling are delegated to the native backend (when available).

use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::player::is_media;

const MAX_SUBTITLE_BYTES: usize = 20 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct Cue {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

#[derive(Debug, Clone, Default)]
pub struct Subtitles {
    pub path: PathBuf,
    /// Cues sorted by start time. Treat as read-only: `active` uses a parallel end-time index.
    pub cues: Vec<Cue>,
    end_index: EndIndex,
}

impl Subtitles {
    fn new(path: PathBuf, cues: Vec<Cue>) -> Self {
        let end_index = EndIndex::build(&cues);
        Self {
            path,
            cues,
            end_index,
        }
    }

    /// Return the active cue with the latest start time. Equal starts use the later source cue.
    pub fn active(&self, t: f64) -> Option<&str> {
        if !t.is_finite() {
            return None;
        }
        let idx = self.cues.partition_point(|c| c.start <= t);
        self.end_index
            .rightmost_ending_after(idx, t)
            .map(|i| self.cues[i].text.as_str())
    }

    pub fn is_empty(&self) -> bool {
        self.cues.is_empty()
    }
}

#[derive(Debug, Clone, Default)]
struct EndIndex {
    tree: Vec<f64>,
}

impl EndIndex {
    fn build(cues: &[Cue]) -> Self {
        if cues.is_empty() {
            return Self::default();
        }
        let leaves = cues.len().next_power_of_two();
        let mut tree = vec![f64::NEG_INFINITY; leaves * 2];
        for (i, cue) in cues.iter().enumerate() {
            tree[leaves + i] = cue.end;
        }
        for i in (1..leaves).rev() {
            tree[i] = tree[i * 2].max(tree[i * 2 + 1]);
        }
        Self { tree }
    }

    fn rightmost_ending_after(&self, limit: usize, t: f64) -> Option<usize> {
        if limit == 0 || self.tree.is_empty() {
            return None;
        }
        self.find(1, 0, self.tree.len() / 2, limit, t)
    }

    fn find(&self, node: usize, start: usize, end: usize, limit: usize, t: f64) -> Option<usize> {
        if start >= limit || self.tree[node] <= t {
            return None;
        }
        if end - start == 1 {
            return Some(start);
        }
        let mid = start + (end - start) / 2;
        self.find(node * 2 + 1, mid, end, limit, t)
            .or_else(|| self.find(node * 2, start, mid, limit, t))
    }
}

/// Load a subtitle file explicitly, or discover a sidecar for `media`.
/// Discovery errors and invalid/empty sidecars are intentionally ignored; use `load` for diagnostics.
pub fn load_for(media: &Path) -> Option<Subtitles> {
    let path = find_sidecar(media)?;
    load(&path).ok().filter(|subs| !subs.is_empty())
}

pub fn load(path: &Path) -> Result<Subtitles, String> {
    let bytes = read_bounded(path)?;
    from_text(path, &decode_text(&bytes))
}

/// Build subtitles from already-decoded text, for callers that own encoding
/// detection (a bounded prefix decoder, for example).
pub fn from_text(path: &Path, text: &str) -> Result<Subtitles, String> {
    let cues = parse(text);
    if cues.is_empty() {
        return Err(format!("{}: no valid subtitle cues found", path.display()));
    }
    Ok(Subtitles::new(path.to_owned(), cues))
}

fn read_bounded(path: &Path) -> Result<Vec<u8>, String> {
    let file = File::open(path)
        .map_err(|e| format!("{}: could not open subtitle: {e}", path.display()))?;
    let size = file
        .metadata()
        .map_err(|e| format!("{}: could not inspect subtitle: {e}", path.display()))?;
    if size.len() > MAX_SUBTITLE_BYTES as u64 {
        return Err(format!(
            "{}: subtitle file is too large ({} bytes; maximum is 20 MiB)",
            path.display(),
            size.len()
        ));
    }

    // Bound the read too, so a file growing after metadata() cannot bypass the guard.
    let mut bytes = Vec::with_capacity(size.len() as usize);
    file.take(MAX_SUBTITLE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("{}: could not read subtitle: {e}", path.display()))?;
    if bytes.len() > MAX_SUBTITLE_BYTES {
        return Err(format!(
            "{}: subtitle file is too large (maximum is 20 MiB)",
            path.display()
        ));
    }
    Ok(bytes)
}

pub fn is_subtitle(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref(),
        Some("srt" | "vtt")
    )
}

#[derive(Debug, Eq, Ord, PartialEq, PartialOrd)]
struct SidecarRank {
    exactness: u8,
    suffix_len: usize,
    extension: u8,
    name: String,
}

/// Find a sidecar in the media's own directory. Selection is case/unicode-insensitive and
/// deterministic: an exact stem match wins, then the shortest language suffix (`.en` before
/// `.en-US`, including forms such as `zh-Hans` and `es-419`), then `.srt` before `.vtt`, then
/// the lowercased file name. Only files and file symlinks are considered; directories, empty
/// names and nested folders are ignored. When nothing ranks, a lone unrelated subtitle is used
/// only if it does not look attached to a different media file in the same directory.
fn find_sidecar(media: &Path) -> Option<PathBuf> {
    let dir = media
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stem = media.file_stem()?.to_string_lossy().to_lowercase();
    let prefix = format!("{stem}.");
    let entries = std::fs::read_dir(dir).ok()?;
    let mut best: Option<(SidecarRank, PathBuf)> = None;
    let mut only: Option<PathBuf> = None;
    let mut other_media_stems: Vec<String> = Vec::new();
    let mut count = 0;

    for entry in entries.flatten() {
        let path = entry.path();
        if !is_subtitle(&path) {
            if is_media(&path) {
                if let Some(other) = path.file_stem() {
                    other_media_stems.push(other.to_string_lossy().to_lowercase());
                }
            }
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if (!kind.is_file() && !kind.is_symlink()) || !path.is_file() {
            continue;
        }

        let file_stem = path.file_stem()?.to_string_lossy().to_lowercase();
        let (exactness, suffix_len) = if file_stem == stem {
            (0, 0)
        } else if let Some(suffix) = file_stem.strip_prefix(&prefix) {
            if is_language_suffix(suffix) {
                (1, suffix.len())
            } else {
                count += 1;
                only = Some(path);
                continue;
            }
        } else {
            count += 1;
            only = Some(path);
            continue;
        };

        let extension = if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("srt"))
        {
            0
        } else {
            1
        };
        let rank = SidecarRank {
            exactness,
            suffix_len,
            extension,
            name: path.file_name()?.to_string_lossy().to_lowercase(),
        };
        if best.as_ref().is_none_or(|(old, _)| rank < *old) {
            best = Some((rank, path));
        }
    }

    best.map(|(_, path)| path).or_else(|| {
        if count != 1 {
            return None;
        }
        let candidate = only?;
        let candidate_stem = candidate.file_stem()?.to_string_lossy().to_lowercase();
        let belongs_elsewhere = other_media_stems.iter().any(|other| {
            *other != stem
                && (*other == candidate_stem
                    || candidate_stem
                        .strip_prefix(&format!("{other}."))
                        .is_some_and(is_language_suffix))
        });
        (!belongs_elsewhere).then_some(candidate)
    })
}

fn is_language_suffix(suffix: &str) -> bool {
    let mut parts = suffix.split('-');
    let language = parts.next().unwrap_or_default();
    (2..=3).contains(&language.len())
        && language.bytes().all(|b| b.is_ascii_alphabetic())
        && parts.all(|part| {
            (part.len() == 2 && part.bytes().all(|b| b.is_ascii_alphabetic()))
                || (part.len() == 3 && part.bytes().all(|b| b.is_ascii_digit()))
                || (part.len() == 4 && part.bytes().all(|b| b.is_ascii_alphabetic()))
        })
}

fn decode_text(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(&bytes[3..]).into_owned();
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        return decode_utf16(&bytes[2..], true);
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        return decode_utf16(&bytes[2..], false);
    }
    String::from_utf8_lossy(bytes).into_owned()
}

fn decode_utf16(bytes: &[u8], little_endian: bool) -> String {
    let mut units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            if little_endian {
                u16::from_le_bytes([pair[0], pair[1]])
            } else {
                u16::from_be_bytes([pair[0], pair[1]])
            }
        })
        .collect();
    if bytes.len() % 2 == 1 {
        units.push(0xFFFD);
    }
    String::from_utf16_lossy(&units)
}

fn parse(text: &str) -> Vec<Cue> {
    let mut cues = Vec::new();
    let mut seen = HashSet::new();
    let mut lines = text.lines().map(str::trim_end).peekable();
    while let Some(line) = lines.next() {
        let Some((start, end)) = parse_time_line(line) else {
            continue;
        };
        let mut body: Vec<String> = Vec::new();
        while let Some(next) = lines.peek() {
            if next.trim().is_empty() {
                lines.next();
                break;
            }
            // Recover the next cue even when a malformed file omits the blank separator.
            if looks_like_time_line(next) {
                break;
            }
            body.push(strip_markup(lines.next().unwrap_or_default().trim()));
        }
        let body = body.join("\n");
        if !body.trim().is_empty() && seen.insert((start.to_bits(), end.to_bits(), body.clone())) {
            cues.push(Cue {
                start,
                end,
                text: body,
            });
        }
    }
    cues.sort_by(|a, b| a.start.total_cmp(&b.start));
    cues
}

fn looks_like_time_line(line: &str) -> bool {
    line.split_once("-->")
        .is_some_and(|(left, _)| left.trim().contains(':'))
}

fn parse_time_line(line: &str) -> Option<(f64, f64)> {
    let (left, right) = line.split_once("-->")?;
    let start = parse_timestamp(left.trim())?;
    let end = parse_timestamp(right.split_whitespace().next()?)?;
    if end <= start {
        return None;
    }
    Some((start, end))
}

fn parse_timestamp(s: &str) -> Option<f64> {
    let mut parts = s.split(':');
    let first = parts.next()?;
    let second = parts.next()?;
    let third = parts.next();
    if parts.next().is_some() {
        return None;
    }
    let (hours, minutes, seconds) = match third {
        Some(seconds) => (
            first.parse::<u64>().ok()?,
            second.parse::<u64>().ok()?,
            seconds,
        ),
        None => (0, first.parse::<u64>().ok()?, second),
    };
    if minutes >= 60 {
        return None;
    }
    let seconds = seconds.replace(',', ".").parse::<f64>().ok()?;
    if !seconds.is_finite() || !(0.0..60.0).contains(&seconds) {
        return None;
    }
    let total = hours as f64 * 3600.0 + minutes as f64 * 60.0 + seconds;
    total.is_finite().then_some(total)
}

fn strip_markup(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find('<') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 1..];
        let Some(delimiter) = after.find(['<', '>']) else {
            out.push('<');
            out.push_str(after);
            return decode_entities(&out)
                .replace("\\N", "\n")
                .replace("\\n", "\n");
        };
        if after.as_bytes()[delimiter] == b'<' {
            out.push('<');
            rest = after;
            continue;
        }

        let tag = &after[..delimiter];
        let name = tag.strip_prefix('/').unwrap_or(tag);
        let name = name.split_whitespace().next().unwrap_or_default();
        let mut chars = name.chars();
        let is_tag = (chars.next().is_some_and(|c| c.is_ascii_alphabetic())
            && chars
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '/')))
            || parse_timestamp(name).is_some();
        if is_tag {
            rest = &after[delimiter + 1..];
        } else {
            out.push('<');
            rest = after;
        }
    }
    out.push_str(rest);
    decode_entities(&out)
        .replace("\\N", "\n")
        .replace("\\n", "\n")
}

fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 1..];
        let Some(end) = after.as_bytes().iter().take(16).position(|&b| b == b';') else {
            out.push('&');
            rest = after;
            continue;
        };
        let entity = &after[..end];
        let decoded = if entity.eq_ignore_ascii_case("amp") {
            Some('&')
        } else if entity.eq_ignore_ascii_case("lt") {
            Some('<')
        } else if entity.eq_ignore_ascii_case("gt") {
            Some('>')
        } else if entity.eq_ignore_ascii_case("quot") {
            Some('"')
        } else if entity.eq_ignore_ascii_case("apos") {
            Some('\'')
        } else if entity.eq_ignore_ascii_case("nbsp") {
            Some(' ')
        } else if let Some(number) = entity.strip_prefix('#') {
            let value = if let Some(hex) = number
                .strip_prefix('x')
                .or_else(|| number.strip_prefix('X'))
            {
                u32::from_str_radix(hex, 16).ok()
            } else {
                number.parse::<u32>().ok()
            };
            value.and_then(char::from_u32)
        } else {
            None
        };

        if let Some(ch) = decoded {
            out.push(ch);
            rest = &after[end + 1..];
        } else {
            out.push('&');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            loop {
                let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir()
                    .join(format!("nova-subs-{label}-{}-{id}", std::process::id()));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("create temp directory: {e}"),
                }
            }
        }

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_subtitle(path: &Path, text: &str) {
        fs::write(path, text).unwrap();
    }

    const ONE_CUE: &str = "1\n00:00:01,000 --> 00:00:02,000\nHello\n";

    #[test]
    fn parses_srt_and_vtt() {
        let srt = "1\n00:00:01,000 --> 00:00:02,500\n<i>Hello</i>\nworld\n\n2\n00:00:03.000 --> 00:00:04.000\nB\n";
        let cues = parse(srt);
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].text, "Hello\nworld");
        assert!((cues[0].start - 1.0).abs() < 1e-6);
        assert!((cues[0].end - 2.5).abs() < 1e-6);

        let vtt = "WEBVTT\n\n00:01.000 --> 00:02.000 align:center\nHi &amp; bye\n";
        let cues = parse(vtt);
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].text, "Hi & bye");
    }

    #[test]
    fn active_cue_lookup() {
        let subs = Subtitles::new(
            PathBuf::new(),
            vec![
                Cue {
                    start: 0.0,
                    end: 1.0,
                    text: "a".into(),
                },
                Cue {
                    start: 1.0,
                    end: 2.0,
                    text: "b".into(),
                },
            ],
        );
        assert_eq!(subs.active(0.5), Some("a"));
        assert_eq!(subs.active(1.5), Some("b"));
        assert_eq!(subs.active(2.0), None);
        assert_eq!(subs.active(f64::NAN), None);
        assert_eq!(subs.active(f64::INFINITY), None);
    }

    #[test]
    fn overlapping_cues_select_latest_start() {
        let subs = Subtitles::new(
            PathBuf::new(),
            vec![
                Cue {
                    start: 0.0,
                    end: 10.0,
                    text: "long".into(),
                },
                Cue {
                    start: 2.0,
                    end: 3.0,
                    text: "short".into(),
                },
                Cue {
                    start: 4.0,
                    end: 5.0,
                    text: "middle".into(),
                },
            ],
        );
        assert_eq!(subs.active(1.0), Some("long"));
        assert_eq!(subs.active(2.5), Some("short"));
        assert_eq!(subs.active(3.5), Some("long"));
        assert_eq!(subs.active(4.5), Some("middle"));
        assert_eq!(subs.active(10.0), None);
    }

    #[test]
    fn overlap_index_skips_many_expired_cues_and_breaks_ties_by_source_order() {
        let mut cues = vec![Cue {
            start: 0.0,
            end: 25_000.0,
            text: "long".into(),
        }];
        for i in 1..=10_000 {
            cues.push(Cue {
                start: i as f64,
                end: i as f64 + 0.5,
                text: format!("short-{i}"),
            });
        }
        cues.push(Cue {
            start: 20_000.0,
            end: 30_000.0,
            text: "first".into(),
        });
        cues.push(Cue {
            start: 20_000.0,
            end: 25_000.0,
            text: "second".into(),
        });
        cues.sort_by(|a, b| a.start.total_cmp(&b.start));
        let subs = Subtitles::new(PathBuf::new(), cues);
        assert_eq!(subs.active(15_000.0), Some("long"));
        assert_eq!(subs.active(21_000.0), Some("second"));
        assert_eq!(subs.active(26_000.0), Some("first"));
    }

    #[test]
    fn multiline_cues_keep_order_and_strip_markup() {
        let srt = "1\n00:00:01,000 --> 00:00:02,000\n<b>first</b>\nsecond\\Nthird\n\n";
        let cues = parse(srt);
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].text, "first\nsecond\nthird");
    }

    #[test]
    fn tags_entities_and_literal_angle_brackets_are_handled_once() {
        let srt = "WEBVTT\n\n00:01.000 --> 00:02.000\n<v Alice><i>Hi</i></v> &amp; &lt;tag&gt; &quot;q&quot; &#39;x&#39; &#x1F600; &amp;lt;\n1 < 2 and 3 > 2\nA --> B\n<00:01.500>unclosed <b\n";
        let cues = parse(srt);
        assert_eq!(cues.len(), 1);
        assert_eq!(
            cues[0].text,
            "Hi & <tag> \"q\" 'x' 😀 &lt;\n1 < 2 and 3 > 2\nA --> B\nunclosed <b"
        );
    }

    #[test]
    fn malformed_and_mixed_timestamps_are_rejected_without_losing_later_cues() {
        let text = concat!(
            "00:00:01,000 --> 00:00:02.000\ncomma and dot\n",
            "00:00:02,000 --> 00:00:03,000\nmissing blank separator\n",
            "00:00:04,000 --> 00:00:03,000\nnegative duration\n",
            "00:00:04,000 --> 00:00:04,000\nzero duration\n",
            "00:60:01,000 --> 00:61:02,000\nbad minutes\n",
            "-00:00:01,000 --> 00:00:02,000\nnegative start\n",
            "00:00:NaN --> 00:00:02,000\nnot finite\n",
            "garbage --> 00:00:02,000\nmalformed\n",
            "00:05.250 --> 00:06.000\nvalid short form\n"
        );
        let cues = parse(text);
        assert_eq!(cues.len(), 3);
        assert_eq!(cues[0].text, "comma and dot");
        assert_eq!(cues[1].text, "missing blank separator");
        assert_eq!(cues[2].text, "valid short form");
        assert_eq!(cues[2].start, 5.25);
        assert!(parse_timestamp("00:00:01,abc").is_none());
        assert!(parse_timestamp("00:00:60").is_none());
        assert!(parse_timestamp("00:00:01:02").is_none());
    }

    #[test]
    fn cues_are_sorted_and_exact_duplicates_are_removed() {
        let text = concat!(
            "00:03.000 --> 00:04.000\nlast\n\n",
            "00:01.000 --> 00:02.000\nfirst\n\n",
            "00:01.000 --> 00:02.000\nfirst\n\n",
            "00:01.000 --> 00:02.500\nsame start, different cue\n"
        );
        let cues = parse(text);
        assert_eq!(cues.len(), 3);
        assert_eq!(cues[0].text, "first");
        assert_eq!(cues[1].text, "same start, different cue");
        assert_eq!(cues[2].text, "last");
        assert!(cues.windows(2).all(|pair| pair[0].start <= pair[1].start));
    }

    #[test]
    fn large_cue_files_parse_and_remain_searchable() {
        let mut text = String::new();
        for i in 0..10_000 {
            text.push_str(&format!(
                "{:02}:{:02}:{:02}.000 --> {:02}:{:02}:{:02}.000\nline {i}\n\n",
                i / 3600,
                (i / 60) % 60,
                i % 60,
                (i + 1) / 3600,
                ((i + 1) / 60) % 60,
                (i + 1) % 60
            ));
            text.push_str(&format!(
                "{:02}:{:02}:{:02}.000 --> {:02}:{:02}:{:02}.000\nline {i}\n\n",
                i / 3600,
                (i / 60) % 60,
                i % 60,
                (i + 1) / 3600,
                ((i + 1) / 60) % 60,
                (i + 1) % 60
            ));
        }
        let cues = parse(&text);
        assert_eq!(cues.len(), 10_000);
        assert_eq!(cues[9_999].text, "line 9999");
        let subs = Subtitles::new(PathBuf::new(), cues);
        assert_eq!(subs.active(5_000.5), Some("line 5000"));
    }

    #[test]
    fn decodes_utf8_and_utf16_boms_with_crlf() {
        let utf8 = b"\xEF\xBB\xBF1\r\n00:00:01,000 --> 00:00:02,000\r\nHello\r\n";
        let cues = parse(&decode_text(utf8));
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].text, "Hello");

        for little_endian in [true, false] {
            let mut bytes = if little_endian {
                vec![0xFF, 0xFE]
            } else {
                vec![0xFE, 0xFF]
            };
            for unit in "WEBVTT\r\n\r\n00:01.000 --> 00:02.000\r\nHi\r\n".encode_utf16() {
                bytes.extend_from_slice(&if little_endian {
                    unit.to_le_bytes()
                } else {
                    unit.to_be_bytes()
                });
            }
            let cues = parse(&decode_text(&bytes));
            assert_eq!(cues.len(), 1);
            assert_eq!(cues[0].text, "Hi");
        }

        let mut odd = vec![0xFF, 0xFE];
        odd.extend_from_slice(&0x0041u16.to_le_bytes());
        odd.push(b'x');
        assert_eq!(decode_text(&odd), "A\u{fffd}");
    }

    #[test]
    fn load_reports_missing_empty_and_malformed_files() {
        let temp = TempDir::new("errors");
        let missing = temp.join("missing.srt");
        let error = load(&missing).unwrap_err();
        assert!(error.contains("missing.srt") && error.contains("could not open"));

        let empty = temp.join("empty.srt");
        write_subtitle(&empty, "");
        let error = load(&empty).unwrap_err();
        assert!(error.contains("empty.srt") && error.contains("no valid subtitle cues"));

        let malformed = temp.join("malformed.srt");
        write_subtitle(
            &malformed,
            "not a subtitle\n00:00:02 --> 00:00:01\nbackwards\n",
        );
        assert!(load(&malformed)
            .unwrap_err()
            .contains("no valid subtitle cues"));
        assert!(load_for(&temp.join("video.mkv")).is_none());
    }

    #[test]
    fn oversized_subtitle_is_refused_and_temp_file_is_cleaned_up() {
        let temp = TempDir::new("oversized");
        let path = temp.join("huge.srt");
        let file = fs::File::create(&path).unwrap();
        file.set_len(MAX_SUBTITLE_BYTES as u64 + 1).unwrap();
        drop(file);

        let error = load(&path).unwrap_err();
        assert!(error.contains("huge.srt"));
        assert!(error.contains("too large"));
        assert!(error.contains("20 MiB"));

        let dir = temp.0.clone();
        drop(temp);
        assert!(!dir.exists());
    }

    #[test]
    fn sidecar_discovery_prefers_case_insensitive_exact_then_language_suffix() {
        let temp = TempDir::new("sidecar-preference");
        let media = temp.join("Movie.MKV");
        write_subtitle(&temp.join("movie.en-US.srt"), ONE_CUE);
        write_subtitle(&temp.join("MOVIE.EN.VTT"), ONE_CUE);
        write_subtitle(&temp.join("unrelated.srt"), ONE_CUE);
        assert_eq!(find_sidecar(&media), Some(temp.join("MOVIE.EN.VTT")));

        write_subtitle(&temp.join("movie.VTT"), ONE_CUE);
        write_subtitle(&temp.join("MOVIE.SRT"), ONE_CUE);
        assert_eq!(find_sidecar(&media), Some(temp.join("MOVIE.SRT")));
    }

    #[test]
    fn sidecar_fallback_requires_exactly_one_file_and_never_recurses() {
        let temp = TempDir::new("sidecar-fallback");
        let media = temp.join("video.mkv");
        let nested = temp.join("nested");
        fs::create_dir(&nested).unwrap();
        write_subtitle(&nested.join("video.en.srt"), ONE_CUE);
        assert_eq!(find_sidecar(&media), None);

        let only = temp.join("only.srt");
        write_subtitle(&only, ONE_CUE);
        assert_eq!(find_sidecar(&media), Some(only));

        write_subtitle(&temp.join("other.vtt"), ONE_CUE);
        assert_eq!(find_sidecar(&media), None);
        assert_eq!(find_sidecar(&temp.join("missing-dir/video.mkv")), None);
    }

    #[test]
    fn sidecar_discovery_ignores_directories_empty_files_and_unrelated_suffixes() {
        let temp = TempDir::new("sidecar-errors");
        let media = temp.join("video.mkv");
        fs::create_dir(temp.join("video.srt")).unwrap();
        write_subtitle(&temp.join("video.trailer.srt"), ONE_CUE);
        write_subtitle(&temp.join("video.en.vtt"), ONE_CUE);
        assert_eq!(find_sidecar(&media), Some(temp.join("video.en.vtt")));

        fs::remove_file(temp.join("video.en.vtt")).unwrap();
        assert_eq!(find_sidecar(&media), Some(temp.join("video.trailer.srt")));
        fs::remove_dir(temp.join("video.srt")).unwrap();
        write_subtitle(&temp.join("video.srt"), "");
        assert!(load_for(&media).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn sidecar_discovery_handles_valid_and_broken_symlinks_nonfatal() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new("sidecar-symlink");
        let media = temp.join("video.mkv");
        let target = temp.join("target.srt");
        write_subtitle(&target, ONE_CUE);
        symlink(&target, temp.join("video.en.srt")).unwrap();
        symlink(temp.join("missing.srt"), temp.join("broken.srt")).unwrap();
        assert_eq!(find_sidecar(&media), Some(temp.join("video.en.srt")));

        fs::remove_file(temp.join("video.en.srt")).unwrap();
        assert_eq!(find_sidecar(&media), Some(target));
    }

    #[test]
    fn is_subtitle_is_case_insensitive() {
        assert!(is_subtitle(Path::new("movie.SRT")));
        assert!(is_subtitle(Path::new("movie.VtT")));
        assert!(!is_subtitle(Path::new("movie.srt.bak")));
        assert!(!is_subtitle(Path::new("movie.mkv")));
    }

    #[test]
    fn sidecar_language_suffix_prefers_shortest_then_srt_then_name() {
        let temp = TempDir::new("sidecar-language");
        let media = temp.join("Movie.mkv");
        write_subtitle(&temp.join("Movie.en-US.srt"), ONE_CUE);
        write_subtitle(&temp.join("movie.fr.vtt"), ONE_CUE);
        // Shortest suffix wins before the srt/vtt tiebreak.
        assert_eq!(find_sidecar(&media), Some(temp.join("movie.fr.vtt")));

        write_subtitle(&temp.join("MOVIE.EN.vtt"), ONE_CUE);
        assert_eq!(find_sidecar(&media), Some(temp.join("MOVIE.EN.vtt")));

        write_subtitle(&temp.join("movie.en.srt"), ONE_CUE);
        assert_eq!(find_sidecar(&media), Some(temp.join("movie.en.srt")));

        write_subtitle(&temp.join("movie.srt"), ONE_CUE);
        assert_eq!(find_sidecar(&media), Some(temp.join("movie.srt")));
    }

    #[test]
    fn sidecar_matching_is_case_and_unicode_insensitive() {
        let temp = TempDir::new("sidecar-unicode");
        let media = temp.join("ÉPISODE.MKV");
        write_subtitle(&temp.join("épisode.EN.SRT"), ONE_CUE);
        assert_eq!(find_sidecar(&media), Some(temp.join("épisode.EN.SRT")));
    }

    #[test]
    fn sidecar_fallback_skips_subtitles_owned_by_another_media_file() {
        let temp = TempDir::new("sidecar-owner");
        let media = temp.join("movie.mkv");
        let other = temp.join("trailer.mp4");
        fs::write(&other, b"media").unwrap();
        write_subtitle(&temp.join("trailer.srt"), ONE_CUE);
        assert_eq!(find_sidecar(&media), None);
        assert_eq!(find_sidecar(&other), Some(temp.join("trailer.srt")));

        write_subtitle(&temp.join("trailer.en.srt"), ONE_CUE);
        assert_eq!(find_sidecar(&media), None);
        fs::remove_file(temp.join("trailer.srt")).unwrap();
        assert_eq!(find_sidecar(&media), None);
        assert_eq!(find_sidecar(&other), Some(temp.join("trailer.en.srt")));
    }

    #[test]
    fn pathological_timestamps_are_rejected_or_accepted_consistently() {
        assert!(parse_timestamp("999999999999999999999:00:00").is_none());
        assert!(parse_timestamp("00:00:1e309").is_none());
        assert_eq!(parse_timestamp("+00:00:01"), Some(1.0));
        assert!(parse_timestamp("00:00:01,5,5").is_none());
        assert_eq!(parse_timestamp("1:02:03.004"), Some(3723.004));
        assert_eq!(
            parse_timestamp("99:59:59.999"),
            Some(99.0 * 3600.0 + 59.0 * 60.0 + 59.999)
        );
    }

    #[test]
    fn ass_overrides_stay_literal_and_ass_line_breaks_expand() {
        let cues = parse("00:01.000 --> 00:02.000\n{\\an8\\i1}Hello\\Nworld\\nnight\n");
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].text, "{\\an8\\i1}Hello\nworld\nnight");
    }

    #[test]
    fn active_matches_brute_force_for_random_overlapping_cues() {
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = || {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            seed >> 12
        };

        let mut cues = Vec::new();
        for i in 0..600 {
            let start = (next() % 1_200) as f64 / 2.0;
            let end = start + 0.5 + (next() % 24) as f64;
            cues.push(Cue {
                start,
                end,
                text: format!("cue-{i}"),
            });
        }
        cues.push(Cue {
            start: 100.0,
            end: f64::MAX,
            text: "forever".into(),
        });
        cues.push(Cue {
            start: 100.0,
            end: 100.5,
            text: "tie".into(),
        });
        cues.sort_by(|a, b| a.start.total_cmp(&b.start));

        let subs = Subtitles::new(PathBuf::new(), cues.clone());
        let brute = |t: f64| -> Option<&str> {
            if !t.is_finite() {
                return None;
            }
            let mut best: Option<(f64, usize)> = None;
            for (i, cue) in cues.iter().enumerate() {
                if cue.start <= t
                    && cue.end > t
                    && best.is_none_or(|(start, index)| {
                        cue.start > start || (cue.start == start && i > index)
                    })
                {
                    best = Some((cue.start, i));
                }
            }
            best.map(|(_, i)| cues[i].text.as_str())
        };

        for step in 0..=4_800 {
            let t = step as f64 / 4.0;
            assert_eq!(subs.active(t), brute(t), "t={t}");
        }
        for cue in &cues {
            for t in [cue.start, cue.end] {
                assert_eq!(subs.active(t), brute(t), "boundary t={t}");
            }
        }
        assert_eq!(subs.active(f64::NAN), None);
        assert_eq!(subs.active(f64::INFINITY), None);
    }
}

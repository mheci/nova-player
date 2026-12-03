//! UI-free CUE sheet parsing for audio albums.
//!
//! A CUE sheet names one or more media files and splits them into tracks by
//! time offsets. This module only produces data: a queue entry carries the
//! media path plus a start offset and optional duration so a caller can pass
//! `--start`/`--end` to native or `-ss`/`-t` to FFmpeg. No playback or GUI happens
//! here.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::playlist_io::{MAX_FILE_BYTES, MAX_LINE_BYTES};
use crate::probe::classify_source;

const MAX_LINES: usize = 20_000;
const MAX_TRACKS: usize = 1_000;
const MAX_TIME_SECS: f64 = 24.0 * 3600.0;
const FRAMES_PER_SEC: f64 = 75.0;

/// One playable range inside a media file. `duration == None` means play to EOF.
#[derive(Debug, Clone, PartialEq)]
pub struct CueQueueEntry {
    pub path: PathBuf,
    pub start: f64,
    pub duration: Option<f64>,
    pub label: String,
    /// `None` for the whole-album entry.
    pub track: Option<u32>,
}

/// A parsed track. Times are seconds from the start of `path`.
#[derive(Debug, Clone, PartialEq)]
pub struct CueTrack {
    pub number: u32,
    pub title: String,
    pub performer: String,
    pub isrc: String,
    pub flags: String,
    pub file_index: usize,
    pub path: PathBuf,
    /// Start of the playable range: INDEX 00 when present, otherwise INDEX 01.
    pub start: f64,
    /// INDEX 01, the nominal start of the track proper.
    pub index01: f64,
    /// Next track's start within the same file; `None` for the last track.
    pub end: Option<f64>,
    /// `end - start`, or `None` when the track runs to EOF.
    pub duration: Option<f64>,
    /// Length of the leading gap (`start..index01`), when one exists.
    pub pregap: Option<f64>,
    /// Trailing silence declared by POSTGAP; not part of the playable range.
    pub postgap: Option<f64>,
    pub display_label: String,
}

/// A parsed album: global metadata, resolved media files and all tracks in
/// sheet order. Tracks from multiple FILE commands are merged into one album;
/// timing is always relative to the track's own file.
#[derive(Debug, Clone, PartialEq)]
pub struct CueAlbum {
    pub path: PathBuf,
    pub title: String,
    pub performer: String,
    pub files: Vec<PathBuf>,
    pub tracks: Vec<CueTrack>,
}

impl CueAlbum {
    /// One queue entry per track. Ranges are non-overlapping: a track runs
    /// from its playback start (including any pregap) to the next track's
    /// playback start. The last track of each file has no end and plays to EOF.
    pub fn queue_entries(&self) -> Vec<CueQueueEntry> {
        self.tracks
            .iter()
            .map(|track| CueQueueEntry {
                path: track.path.clone(),
                start: track.start,
                duration: track.duration,
                label: track.display_label.clone(),
                track: Some(track.number),
            })
            .collect()
    }

    /// A single entry for the whole album, starting at the first media file.
    /// Multi-file albums need `queue_entries()` to cover every file.
    pub fn album_entry(&self) -> Option<CueQueueEntry> {
        Some(CueQueueEntry {
            path: self.files.first()?.clone(),
            start: 0.0,
            duration: None,
            label: self.title.clone(),
            track: None,
        })
    }
}

/// True when `path` has a `.cue` extension (case-insensitive).
// shortcut: extension-only detection; sniff text when extensionless sheets must be found.
pub fn is_cue(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("cue"))
}

/// Read and parse a CUE sheet, resolving FILE paths relative to the sheet.
pub fn parse_cue(path: &Path) -> Result<CueAlbum, String> {
    let bytes = read_bounded(path)?;
    parse_cue_bytes(path, &bytes)
}

/// Decode raw bytes (UTF-8/BOM with a byte-preserving Latin-1 fallback) and parse.
pub fn parse_cue_bytes(path: &Path, bytes: &[u8]) -> Result<CueAlbum, String> {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => bytes.iter().map(|&byte| byte as char).collect(),
    };
    parse_cue_text(path, &text)
}

/// Parse already-decoded text. Exposed for callers that own decoding.
pub fn parse_cue_text(path: &Path, text: &str) -> Result<CueAlbum, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() > MAX_LINES {
        return Err(format!(
            "{}: CUE sheet has {} lines (limit {MAX_LINES})",
            path.display(),
            lines.len()
        ));
    }
    for line in &lines {
        if line.len() > MAX_LINE_BYTES {
            return Err(format!(
                "{}: CUE line is {} bytes (limit {MAX_LINE_BYTES})",
                path.display(),
                line.len()
            ));
        }
    }

    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut files: Vec<PathBuf> = Vec::new();
    let mut raw_tracks: Vec<RawTrack> = Vec::new();
    let mut current_file: Option<usize> = None;
    let mut current_track: Option<usize> = None;
    let mut skip_track = false;
    let mut album_title = String::new();
    let mut album_performer = String::new();

    for (offset, raw_line) in lines.iter().enumerate() {
        let where_ = format!("{} line {}", path.display(), offset + 1);
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let (command, rest) = match line.split_once(char::is_whitespace) {
            Some((command, rest)) => (command, rest.trim_start()),
            None => (line, ""),
        };

        if command.eq_ignore_ascii_case("FILE") {
            let (name, _) = take_token(rest);
            if name.is_empty() {
                return Err(format!("{where_}: FILE has no name"));
            }
            let candidate = Path::new(&name);
            let resolved = if candidate.is_absolute() || classify_source(candidate).is_remote() {
                candidate.to_owned()
            } else {
                parent.join(candidate)
            };
            files.push(resolved);
            current_file = Some(files.len() - 1);
            current_track = None;
            skip_track = false;
        } else if command.eq_ignore_ascii_case("TRACK") {
            let (number, remainder) = take_token(rest);
            let number = number
                .parse::<u32>()
                .ok()
                .filter(|number| (1..=99).contains(number))
                .ok_or_else(|| format!("{where_}: malformed TRACK number {number:?}"))?;
            let (kind, _) = take_token(remainder);
            if files.is_empty() || current_file.is_none() {
                return Err(format!("{where_}: TRACK before FILE"));
            }
            if raw_tracks.len() >= MAX_TRACKS {
                return Err(format!("CUE sheet has more than {MAX_TRACKS} tracks"));
            }
            skip_track = !kind.eq_ignore_ascii_case("AUDIO");
            current_track = if skip_track {
                None
            } else {
                raw_tracks.push(RawTrack {
                    number,
                    file_index: current_file.expect("FILE was checked"),
                    ..RawTrack::default()
                });
                Some(raw_tracks.len() - 1)
            };
        } else if command.eq_ignore_ascii_case("TITLE") || command.eq_ignore_ascii_case("PERFORMER")
        {
            if skip_track {
                continue;
            }
            let (value, _) = take_token(rest);
            if let Some(index) = current_track.filter(|_| !skip_track) {
                if command.eq_ignore_ascii_case("TITLE") {
                    raw_tracks[index].title = value;
                } else {
                    raw_tracks[index].performer = value;
                }
            } else if command.eq_ignore_ascii_case("TITLE") {
                album_title = value;
            } else {
                album_performer = value;
            }
        } else if command.eq_ignore_ascii_case("INDEX") {
            let (number, remainder) = take_token(rest);
            let Some(index) = current_track.filter(|_| !skip_track) else {
                if skip_track {
                    continue;
                }
                return Err(format!("{where_}: INDEX before TRACK"));
            };
            let (time, _) = take_token(remainder);
            let time = parse_time(&time)
                .ok_or_else(|| format!("{where_}: malformed INDEX time {time:?}"))?;
            // Other index points (CD-i, data tracks) are not playable ranges.
            let slot = match number.as_str() {
                "00" => &mut raw_tracks[index].index00,
                "01" => &mut raw_tracks[index].index01,
                _ => continue,
            };
            if slot.replace(time).is_some() {
                return Err(format!("{where_}: duplicate INDEX {number}"));
            }
        } else if command.eq_ignore_ascii_case("PREGAP") || command.eq_ignore_ascii_case("POSTGAP")
        {
            let Some(index) = current_track.filter(|_| !skip_track) else {
                if !skip_track {
                    return Err(format!("{where_}: {command} before TRACK"));
                }
                continue;
            };
            let (value, _) = take_token(rest);
            let time = parse_time(&value)
                .ok_or_else(|| format!("{where_}: malformed {command} time {value:?}"))?;
            let slot = if command.eq_ignore_ascii_case("PREGAP") {
                &mut raw_tracks[index].pregap
            } else {
                &mut raw_tracks[index].postgap
            };
            if slot.replace(time).is_some() {
                return Err(format!("{where_}: duplicate {command}"));
            }
        } else if command.eq_ignore_ascii_case("ISRC") || command.eq_ignore_ascii_case("FLAGS") {
            let Some(index) = current_track.filter(|_| !skip_track) else {
                if !skip_track {
                    return Err(format!("{where_}: {command} before TRACK"));
                }
                continue;
            };
            if command.eq_ignore_ascii_case("ISRC") {
                raw_tracks[index].isrc = take_token(rest).0;
            } else {
                // FLAGS can hold several whitespace-separated flags.
                raw_tracks[index].flags = sanitize(rest);
            }
        }
        // REM (comments) and unknown extension commands are accepted and ignored.
    }

    if files.is_empty() {
        return Err(format!("{path:?}: missing FILE"));
    }
    if raw_tracks.is_empty() {
        return Err(format!("{}: no TRACK AUDIO found", path.display()));
    }

    let mut tracks = Vec::with_capacity(raw_tracks.len());
    let mut previous: Option<(usize, f64, f64)> = None; // (file, start, index01)
    for raw in raw_tracks {
        let Some(index01) = raw.index01 else {
            return Err(format!(
                "{}: track {} has no INDEX 01",
                path.display(),
                raw.number
            ));
        };
        let start = raw
            .index00
            .unwrap_or_else(|| index01 - raw.pregap.unwrap_or(0.0));
        if start < 0.0 || start > index01 || !start.is_finite() {
            return Err(format!(
                "{}: track {} has a negative or invalid pregap",
                path.display(),
                raw.number
            ));
        }
        if let Some((_file, prev_start, prev_index01)) =
            previous.filter(|(file, ..)| *file == raw.file_index)
        {
            if start < prev_start || index01 <= prev_index01 {
                return Err(format!(
                    "{}: tracks {} and {} overlap",
                    path.display(),
                    raw.number.saturating_sub(1),
                    raw.number
                ));
            }
        }
        previous = Some((raw.file_index, start, index01));

        let title = if raw.title.is_empty() {
            format!("Track {:02}", raw.number)
        } else {
            raw.title.clone()
        };
        let mut display_label = format!("{:02}. {title}", raw.number);
        if !raw.performer.is_empty() && raw.performer != album_performer {
            display_label.push_str(&format!(" — {}", raw.performer));
        }

        tracks.push(CueTrack {
            number: raw.number,
            title,
            performer: raw.performer,
            isrc: raw.isrc,
            flags: raw.flags,
            file_index: raw.file_index,
            path: files[raw.file_index].clone(),
            start,
            index01,
            end: None,
            duration: None,
            pregap: (start < index01).then_some(index01 - start),
            postgap: raw.postgap,
            display_label,
        });
    }

    // Fill in ends per file: a track ends where the next one in the same file
    // begins, so ranges partition the file without overlaps or gaps.
    // shortcut: the final track has no end because CUE sheets carry no media duration; probe the file when an exact end is needed.
    for index in 0..tracks.len().saturating_sub(1) {
        if tracks[index].file_index == tracks[index + 1].file_index {
            let end = tracks[index + 1].start;
            tracks[index].end = Some(end);
            tracks[index].duration = Some(end - tracks[index].start);
        }
    }

    Ok(CueAlbum {
        path: path.to_owned(),
        title: album_title,
        performer: album_performer,
        files,
        tracks,
    })
}

#[derive(Default)]
struct RawTrack {
    number: u32,
    file_index: usize,
    title: String,
    performer: String,
    isrc: String,
    flags: String,
    index00: Option<f64>,
    index01: Option<f64>,
    pregap: Option<f64>,
    postgap: Option<f64>,
}

fn read_bounded(path: &Path) -> Result<Vec<u8>, String> {
    let file = File::open(path)
        .map_err(|e| format!("{}: could not open CUE sheet: {e}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("{}: could not read CUE sheet: {e}", path.display()))?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(format!(
            "{}: CUE sheet is larger than {MAX_FILE_BYTES} bytes",
            path.display()
        ));
    }
    Ok(bytes)
}

/// `MM:SS:FF` (or `HH:MM:SS:FF`), frames at 75 fps.
fn parse_time(raw: &str) -> Option<f64> {
    let parts: Vec<&str> = raw.split(':').collect();
    let (hours, minutes, seconds, frames) = match parts.as_slice() {
        [minutes, seconds, frames] => ("0", *minutes, *seconds, *frames),
        [hours, minutes, seconds, frames] => (*hours, *minutes, *seconds, *frames),
        _ => return None,
    };
    let number = |part: &str| -> Option<u64> {
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        part.parse().ok()
    };
    let hours = number(hours)?;
    let minutes = number(minutes)?;
    let seconds = number(seconds)?;
    let frames = number(frames)?;
    if minutes >= 60 || seconds >= 60 || frames >= 75 {
        return None;
    }
    let total = hours as f64 * 3600.0
        + minutes as f64 * 60.0
        + seconds as f64
        + frames as f64 / FRAMES_PER_SEC;
    (total <= MAX_TIME_SECS && total.is_finite()).then_some(total)
}

/// Split a quoted or bare value, returning any trailing text.
fn take_token(raw: &str) -> (String, &str) {
    let raw = raw.trim_start();
    if let Some(rest) = raw.strip_prefix('"') {
        if let Some(end) = rest.find('"') {
            return (sanitize(&rest[..end]), rest[end + 1..].trim_start());
        }
    }
    let end = raw.find(char::is_whitespace).unwrap_or(raw.len());
    (sanitize(&raw[..end]), raw[end..].trim_start())
}

fn sanitize(raw: &str) -> String {
    raw.chars()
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
                let path = std::env::temp_dir().join(format!(
                    "nova-cue-sheet-{label}-{}-{id}",
                    std::process::id()
                ));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("create temp directory: {e}"),
                }
            }
        }

        fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, bytes).unwrap();
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const ALBUM: &str = concat!(
        "REM GENRE Electronic\r\n",
        "REM DATE 1999\r\n",
        "PERFORMER \"Album Artist\"\r\n",
        "TITLE \"Album Title\"\r\n",
        "FILE \"disc.flac\" WAVE\r\n",
        "  TRACK 01 AUDIO\r\n",
        "    TITLE \"First Track\"\r\n",
        "    INDEX 01 00:00:00\r\n",
        "  TRACK 02 AUDIO\r\n",
        "    PERFORMER \"Guest Artist\"\r\n",
        "    TITLE \"Second Track\"\r\n",
        "    INDEX 00 00:58:00\r\n",
        "    INDEX 01 01:00:00\r\n",
    );

    #[test]
    fn single_file_album_builds_tracks_and_queue_entries() {
        let temp = TempDir::new("single");
        let cue = temp.write("album.cue", ALBUM.as_bytes());
        let album = parse_cue(&cue).unwrap();
        assert_eq!(album.title, "Album Title");
        assert_eq!(album.performer, "Album Artist");
        assert_eq!(album.files, vec![temp.0.join("disc.flac")]);
        assert_eq!(album.tracks.len(), 2);

        let first = &album.tracks[0];
        assert_eq!(first.number, 1);
        assert_eq!(first.title, "First Track");
        assert_eq!(first.path, temp.0.join("disc.flac"));
        assert_eq!(first.start, 0.0);
        assert_eq!(first.index01, 0.0);
        assert_eq!(first.end, Some(58.0));
        assert_eq!(first.duration, Some(58.0));
        assert_eq!(first.pregap, None);
        assert_eq!(first.display_label, "01. First Track");

        let second = &album.tracks[1];
        assert_eq!(second.performer, "Guest Artist");
        assert_eq!(second.start, 58.0);
        assert_eq!(second.index01, 60.0);
        assert_eq!(second.end, None);
        assert_eq!(second.duration, None);
        assert_eq!(second.pregap, Some(2.0));
        assert_eq!(second.display_label, "02. Second Track — Guest Artist");

        assert_eq!(
            album.queue_entries(),
            vec![
                CueQueueEntry {
                    path: temp.0.join("disc.flac"),
                    start: 0.0,
                    duration: Some(58.0),
                    label: "01. First Track".into(),
                    track: Some(1),
                },
                CueQueueEntry {
                    path: temp.0.join("disc.flac"),
                    start: 58.0,
                    duration: None,
                    label: "02. Second Track — Guest Artist".into(),
                    track: Some(2),
                },
            ]
        );
        assert_eq!(
            album.album_entry(),
            Some(CueQueueEntry {
                path: temp.0.join("disc.flac"),
                start: 0.0,
                duration: None,
                label: "Album Title".into(),
                track: None,
            })
        );
        assert!(is_cue(&cue));
        assert!(is_cue(Path::new("ALBUM.CUE")));
        assert!(!is_cue(Path::new("album.m3u")));
    }

    #[test]
    fn multi_file_album_merges_tracks_with_per_file_timelines() {
        let temp = TempDir::new("multi");
        let text = concat!(
            "TITLE \"Two Disc Album\"\n",
            "FILE \"disc1.flac\" WAVE\n",
            "  TRACK 01 AUDIO\n    TITLE \"A1\"\n    INDEX 01 00:00:00\n",
            "  TRACK 02 AUDIO\n    TITLE \"A2\"\n    INDEX 01 01:00:00\n",
            "FILE \"sub/disc2.flac\" WAVE\n",
            "  TRACK 03 AUDIO\n    TITLE \"B1\"\n    INDEX 01 00:00:00\n",
            "  TRACK 04 AUDIO\n    TITLE \"B2\"\n    INDEX 01 02:00:00\n",
        );
        let cue = temp.write("multi.cue", text.as_bytes());
        let album = parse_cue(&cue).unwrap();
        assert_eq!(album.files.len(), 2);
        assert_eq!(album.tracks.len(), 4);
        assert_eq!(
            album
                .tracks
                .iter()
                .map(|track| track.path.clone())
                .collect::<Vec<_>>(),
            vec![
                temp.0.join("disc1.flac"),
                temp.0.join("disc1.flac"),
                temp.0.join("sub/disc2.flac"),
                temp.0.join("sub/disc2.flac"),
            ]
        );
        assert_eq!(album.tracks[0].duration, Some(60.0));
        assert_eq!(album.tracks[1].end, None); // last track of disc 1: EOF
        assert_eq!(album.tracks[1].file_index, 0);
        assert_eq!(album.tracks[2].file_index, 1);
        assert_eq!(album.tracks[2].start, 0.0); // timeline resets per file
        assert_eq!(album.tracks[2].duration, Some(120.0));
        assert_eq!(album.queue_entries().len(), 4);
        assert_eq!(album.album_entry().unwrap().path, temp.0.join("disc1.flac"));
    }

    #[test]
    fn pregap_flags_isrc_postgap_and_case_insensitive_commands() {
        let temp = TempDir::new("pregap");
        let text = concat!(
            "title \"Case Album\"\n",
            "file \"track.flac\" wave\n",
            "  track 01 audio\n",
            "    isrc USAAA1234567\n",
            "    flags DCP 4CH\n",
            "    pregAP 00:01:00\n",
            "    index 01 00:02:00\n",
            "    postgap 00:00:50\n",
        );
        let cue = temp.write("lower.cue", text.as_bytes());
        let album = parse_cue(&cue).unwrap();
        let track = &album.tracks[0];
        assert_eq!(album.title, "Case Album");
        assert_eq!(track.isrc, "USAAA1234567");
        assert_eq!(track.flags, "DCP 4CH");
        assert_eq!(track.start, 1.0); // INDEX 01 minus PREGAP
        assert_eq!(track.index01, 2.0);
        assert_eq!(track.pregap, Some(1.0));
        assert!((track.postgap.unwrap() - 50.0 / 75.0).abs() < 1e-9);
        assert_eq!(track.end, None); // POSTGAP is trailing silence, not playable range
        assert_eq!(track.duration, None);
        assert_eq!(track.display_label, "01. Track 01");
    }

    #[test]
    fn utf8_bom_latin1_and_crlf_are_decoded() {
        let temp = TempDir::new("encoding");
        let utf8 = b"\xEF\xBB\xBFREM caf\xC3\xA9\r\nTITLE \"Caf\xC3\xA9 \xE2\x98\x95\"\r\nFILE \"piste.flac\" WAVE\r\nTRACK 01 AUDIO\r\nTITLE \"Premier\"\r\nINDEX 01 00:00:00\r\n";
        let cue = temp.write("utf8.cue", utf8);
        assert_eq!(parse_cue(&cue).unwrap().title, "Café ☕");

        let latin = b"REM caf\xe9\r\nTITLE \"Caf\xe9\"\r\nFILE \"piste.flac\" WAVE\r\nTRACK 01 AUDIO\r\nINDEX 01 00:00:00\r\n";
        let cue = temp.write("latin.cue", latin);
        assert_eq!(parse_cue(&cue).unwrap().title, "Café");
    }

    #[test]
    fn missing_file_and_bad_index_are_rejected() {
        let temp = TempDir::new("invalid");
        let cases = [
            "TITLE \"No file\"\nTRACK 01 AUDIO\nINDEX 01 00:00:00\n",
            "FILE \"a.flac\" WAVE\nTRACK 01 AUDIO\nTITLE \"No index\"\n",
            "FILE \"a.flac\" WAVE\nINDEX 01 00:00:00\nTRACK 01 AUDIO\n",
            "FILE \"a.flac\" WAVE\nTRACK 01 AUDIO\nINDEX 01 abc\n",
            "FILE \"a.flac\" WAVE\nTRACK 01 AUDIO\nINDEX 01 00:60:00\n",
            "FILE \"a.flac\" WAVE\nTRACK 01 AUDIO\nINDEX 01 00:00:75\n",
            "FILE \"a.flac\" WAVE\nTRACK 01 AUDIO\nINDEX 01 -00:01:00\n",
            "FILE \"a.flac\" WAVE\nTRACK 01 AUDIO\nINDEX 01 00:00:00\nINDEX 01 00:00:01\n",
            "FILE \"a.flac\" WAVE\nTRACK 01 AUDIO\nINDEX 02 00:00:00\n",
            "FILE \"a.flac\" WAVE\nTRACK 01 VIDEO\nINDEX 01 00:00:00\n",
            "FILE \"a.flac\" WAVE\nTRACK 100 AUDIO\nINDEX 01 00:00:00\n",
        ];
        for (i, text) in cases.iter().enumerate() {
            let cue = temp.write(&format!("case{i}.cue"), text.as_bytes());
            assert!(parse_cue(&cue).is_err(), "accepted {text:?}");
        }
        assert!(parse_cue(&temp.0.join("missing.cue")).is_err());
    }

    #[test]
    fn overlapping_and_negative_times_are_rejected() {
        let temp = TempDir::new("overlap");
        let text = concat!(
            "FILE \"a.flac\" WAVE\n",
            "TRACK 01 AUDIO\nINDEX 01 01:00:00\n",
            "TRACK 02 AUDIO\nINDEX 01 00:30:00\n",
        );
        let cue = temp.write("overlap.cue", text.as_bytes());
        let error = parse_cue(&cue).unwrap_err();
        assert!(error.contains("overlap"), "{error}");

        let text = concat!(
            "FILE \"a.flac\" WAVE\n",
            "TRACK 01 AUDIO\nINDEX 01 00:00:00\n",
            "TRACK 02 AUDIO\nINDEX 01 00:00:00\n",
        );
        let cue = temp.write("equal.cue", text.as_bytes());
        assert!(parse_cue(&cue).is_err());

        let text = concat!(
            "FILE \"a.flac\" WAVE\n",
            "TRACK 01 AUDIO\nPREGAP 00:03:00\nINDEX 01 00:02:00\n",
        );
        let cue = temp.write("negative.cue", text.as_bytes());
        assert!(parse_cue(&cue).unwrap_err().contains("negative"));
        assert!(parse_time("1:2:3:4:5").is_none());
        assert!(parse_time("aa:00:00").is_none());
        assert!(parse_time("+1:00:00").is_none());
        assert!(parse_time("25:00:00:00").is_none());
        assert_eq!(parse_time("01:02:03"), Some(62.0 + 3.0 / 75.0));
    }

    #[test]
    fn bounds_are_enforced() {
        let temp = TempDir::new("bounds");
        let cue = temp.write(
            "huge.cue",
            vec![b'x'; MAX_FILE_BYTES as usize + 1].as_slice(),
        );
        assert!(parse_cue(&cue).is_err());

        let cue = temp.write(
            "long.cue",
            format!("REM {}\n", "x".repeat(MAX_LINE_BYTES + 1)).as_bytes(),
        );
        assert!(parse_cue(&cue).is_err());

        let mut text = String::from("FILE \"a.flac\" WAVE\n");
        for _ in 0..=MAX_TRACKS {
            text.push_str("TRACK 01 AUDIO\nINDEX 01 00:00:00\n");
        }
        let cue = temp.write("many.cue", text.as_bytes());
        assert!(parse_cue(&cue).is_err());

        let text = format!("{}\n", "REM x\n".repeat(MAX_LINES + 1));
        let cue = temp.write("lines.cue", text.as_bytes());
        assert!(parse_cue(&cue).is_err());
    }

    #[test]
    fn text_is_sanitized_and_paths_resolve_relatively() {
        let temp = TempDir::new("sanitize");
        let text = "TITLE \"Café\u{7}  Club\"\nFILE \"sub/a.flac\u{1}\" WAVE\nTRACK 01 AUDIO\nINDEX 01 00:00:00\n";
        let cue = temp.write("sanitize.cue", text.as_bytes());
        let album = parse_cue(&cue).unwrap();
        assert_eq!(album.title, "Café Club");
        assert_eq!(album.files, vec![temp.0.join("sub/a.flac")]);
        assert_eq!(album.tracks[0].path, temp.0.join("sub/a.flac"));
    }
}

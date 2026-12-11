//! Container chapters for the Rust playback path. Symphonia supplies chapters
//! for formats that expose them (MKV, Ogg, FLAC, RIFF); MP4/MOV chapter lists
//! use the Nero `chpl` atom, which Symphonia does not read yet.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use symphonia::core::formats::prelude::{ChapterGroup, ChapterGroupItem};
use symphonia::core::meta::StandardTag;

#[derive(Clone, Debug, PartialEq)]
pub struct MediaChapter {
    pub start: f64,
    pub end: Option<f64>,
    pub title: Option<String>,
}

/// Chapters from the open demuxer, flattened into media order.
pub(crate) fn from_group(group: &ChapterGroup) -> Vec<MediaChapter> {
    let mut chapters = Vec::new();
    flatten(group, &mut chapters);
    chapters
}

fn flatten(group: &ChapterGroup, out: &mut Vec<MediaChapter>) {
    for item in &group.items {
        match item {
            ChapterGroupItem::Chapter(chapter) => {
                let title = chapter.tags.iter().find_map(|tag| match &tag.std {
                    Some(StandardTag::ChapterTitle(title)) => Some(title.to_string()),
                    _ => tag
                        .raw
                        .value
                        .to_string()
                        .strip_prefix("title=")
                        .map(str::to_owned),
                });
                out.push(MediaChapter {
                    start: chapter.start_time.as_secs_f64(),
                    end: chapter.end_time.map(|time| time.as_secs_f64()),
                    title,
                });
            }
            ChapterGroupItem::Group(nested) => flatten(nested, out),
        }
    }
}

/// Read Nero `chpl` chapters from an MP4/MOV without decoding media data.
pub(crate) fn mp4_chapters(path: &Path) -> Vec<MediaChapter> {
    if !is_mp4(path) {
        return Vec::new();
    }
    let Ok(mut file) = File::open(path) else {
        return Vec::new();
    };
    let Ok(len) = file.metadata().map(|meta| meta.len()) else {
        return Vec::new();
    };
    mp4_chapters_from_reader(&mut file, len)
}

/// Read Nero `chpl` chapters from any seekable MP4/MOV reader.
pub(crate) fn mp4_chapters_from_reader<R: Read + Seek>(
    reader: &mut R,
    len: u64,
) -> Vec<MediaChapter> {
    let mut chapters = Vec::new();
    let _ = scan_boxes(reader, 0, len, 0, &mut chapters);
    chapters.sort_by(|a, b| a.start.total_cmp(&b.start));
    chapters
}

fn is_mp4(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "mp4" | "m4v" | "m4a" | "mov"
            )
        })
}

const MAX_BOX_DEPTH: u8 = 4;
const MAX_CHAPTERS: usize = 1024;
const MAX_CHPL_BYTES: u64 = 1024 * 1024;

fn scan_boxes<R: Read + Seek>(
    file: &mut R,
    mut position: u64,
    end: u64,
    depth: u8,
    chapters: &mut Vec<MediaChapter>,
) -> io::Result<()> {
    if depth > MAX_BOX_DEPTH {
        return Ok(());
    }
    while position.saturating_add(8) <= end {
        file.seek(SeekFrom::Start(position))?;
        let mut header = [0u8; 8];
        file.read_exact(&mut header)?;
        let size32 = u32::from_be_bytes(header[..4].try_into().expect("four bytes"));
        let kind = &header[4..8];
        let (size, header_len) = if size32 == 1 {
            let mut extended = [0u8; 8];
            file.read_exact(&mut extended)?;
            (u64::from_be_bytes(extended), 16u64)
        } else if size32 == 0 {
            (end.saturating_sub(position), 8u64)
        } else {
            (u64::from(size32), 8u64)
        };
        let Some(box_end) = position.checked_add(size) else {
            break;
        };
        if size < header_len || box_end > end {
            break;
        }
        let payload = position + header_len;
        match kind {
            b"moov" | b"udta" => {
                scan_boxes(file, payload, box_end, depth + 1, chapters)?;
            }
            b"chpl" => parse_chpl(file, payload, box_end, chapters)?,
            _ => {}
        }
        position = box_end;
    }
    Ok(())
}

fn parse_chpl<R: Read + Seek>(
    file: &mut R,
    start: u64,
    end: u64,
    chapters: &mut Vec<MediaChapter>,
) -> io::Result<()> {
    let length = end.saturating_sub(start);
    if !(9..=MAX_CHPL_BYTES).contains(&length) {
        return Ok(());
    }
    file.seek(SeekFrom::Start(start))?;
    let mut data = Vec::with_capacity(length as usize);
    file.take(length).read_to_end(&mut data)?;
    // version (1), flags (3), reserved (4), count (1), entries.
    let count = data[8] as usize;
    let mut offset = 9;
    for _ in 0..count.min(MAX_CHAPTERS) {
        if offset + 9 > data.len() {
            break;
        }
        let start = u64::from_be_bytes(data[offset..offset + 8].try_into().expect("eight bytes"));
        let title_len = data[offset + 8] as usize;
        offset += 9;
        if offset + title_len > data.len() {
            break;
        }
        let title = String::from_utf8_lossy(&data[offset..offset + title_len])
            .trim()
            .to_owned();
        offset += title_len;
        chapters.push(MediaChapter {
            // Nero chapter starts are 100 ns units.
            start: start as f64 / 10_000_000.0,
            end: None,
            title: (!title.is_empty()).then_some(title),
        });
    }
    Ok(())
}

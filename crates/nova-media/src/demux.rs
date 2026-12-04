use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use symphonia::core::codecs::CodecParameters;
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::{probe::Hint, FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::{MetadataOptions, StandardTag, Tag};
use symphonia::core::units::Time;

use crate::bitstream::{self, BitstreamFormat, NalLengthSize, NalSyntax};
use crate::chapter::{self, MediaChapter};
use crate::error::MediaError;
use crate::frame::{MediaDecoders, MediaOutput};
use crate::packet::Packet;
use crate::track::{Track, TrackKind};

/// One ISO-BMFF box header: total size and the offset where its payload begins.
struct BoxHeader {
    size: u64,
    payload: u64,
    kind: [u8; 4],
}

/// Read a box header at `pos`, supporting 32-bit, 64-bit and to-EOF sizes.
fn box_header(file: &mut File, pos: u64, end: u64) -> Option<BoxHeader> {
    if pos + 8 > end {
        return None;
    }
    file.seek(SeekFrom::Start(pos)).ok()?;
    let mut bytes = [0u8; 16];
    file.read_exact(&mut bytes[..8]).ok()?;
    let small = u32::from_be_bytes(bytes[..4].try_into().ok()?) as u64;
    let (size, header) = if small == 1 {
        file.read_exact(&mut bytes[8..]).ok()?;
        (u64::from_be_bytes(bytes[8..].try_into().ok()?), 16u64)
    } else if small == 0 {
        (end.saturating_sub(pos), 8u64)
    } else {
        (small, 8u64)
    };
    if size < header || pos + size > end {
        return None;
    }
    Some(BoxHeader {
        size,
        payload: pos + header,
        kind: bytes[4..8].try_into().ok()?,
    })
}

/// Walk `moov` children for a `trak` box, then its `tkhd` display matrix.
fn rotation_in_container(file: &mut File, start: u64, end: u64) -> i32 {
    let mut pos = start;
    while let Some(header) = box_header(file, pos, end) {
        if &header.kind == b"trak" {
            let mut child = header.payload;
            let track_end = pos + header.size;
            while let Some(tkhd) = box_header(file, child, track_end) {
                if &tkhd.kind == b"tkhd" {
                    if let Some(degrees) = tkhd_rotation(file, tkhd.payload, tkhd.size) {
                        if degrees != 0 {
                            return degrees;
                        }
                    }
                    break;
                }
                child += tkhd.size;
            }
        }
        pos += header.size;
    }
    0
}

/// Decode one `tkhd` payload. Returns `None` for malformed or identity matrices.
fn tkhd_rotation(file: &mut File, payload: u64, size: u64) -> Option<i32> {
    if size < 8 {
        return None;
    }
    file.seek(SeekFrom::Start(payload)).ok()?;
    let mut version = [0u8; 4];
    file.read_exact(&mut version).ok()?;
    let matrix = payload + if version[0] == 1 { 52 } else { 40 };
    if matrix + 36 > payload + size {
        return None;
    }
    file.seek(SeekFrom::Start(matrix)).ok()?;
    let mut words = [0u8; 36];
    file.read_exact(&mut words).ok()?;
    let word = |offset: usize| {
        u32::from_be_bytes(words[offset..offset + 4].try_into().unwrap_or_default())
    };
    let (a, b, c, d, w) = (word(0), word(4), word(8), word(12), word(32));
    if w != 0x4000_0000
        || !matches!(a, 0 | 0x0001_0000 | 0xffff_0000)
        || !matches!(b, 0 | 0x0001_0000 | 0xffff_0000)
        || !matches!(c, 0 | 0x0001_0000 | 0xffff_0000)
        || !matches!(d, 0 | 0x0001_0000 | 0xffff_0000)
    {
        return None;
    }
    let signed = |value: u32| (value as i32) as f64 / 65_536.0;
    // Symphonia stores the raw display matrix; ffprobe negates `atan2(b, a)`.
    Some(-(signed(b).atan2(signed(a)).to_degrees().round() as i32))
}

/// Locate `moov` by walking box headers, so a late `moov` in a large file is
/// still found. Non-MP4 files cost one 12-byte header read.
fn mp4_rotation(path: &Path) -> i32 {
    let Ok(mut file) = File::open(path) else {
        return 0;
    };
    let end = file.seek(SeekFrom::End(0)).unwrap_or(0);
    if end < 12 {
        return 0;
    }
    let mut header = [0u8; 12];
    if file.seek(SeekFrom::Start(0)).is_err() || file.read_exact(&mut header).is_err() {
        return 0;
    }
    if &header[4..8] != b"ftyp" && &header[4..8] != b"moov" {
        return 0;
    }
    let mut pos = 0u64;
    while let Some(box_header) = box_header(&mut file, pos, end) {
        if &box_header.kind == b"moov" {
            return rotation_in_container(&mut file, box_header.payload, pos + box_header.size);
        }
        pos += box_header.size;
    }
    0
}

/// Normalize container tags to the keys the ffprobe-shaped tag parser reads.
/// `tag.std` covers Matroska targets such as `ALBUM@ARTIST`; the raw fallback
/// drops the target prefix (`TRACK@ARTIST` -> `artist`).
fn tag_key(tag: &Tag) -> String {
    if let Some(std) = &tag.std {
        let key = match std {
            StandardTag::TrackTitle(_) | StandardTag::MovieTitle(_) => "title",
            StandardTag::Artist(_) | StandardTag::Performer(_) => "artist",
            StandardTag::Album(_) => "album",
            StandardTag::AlbumArtist(_) => "album_artist",
            StandardTag::Genre(_) => "genre",
            StandardTag::Comment(_) => "comment",
            StandardTag::Description(_) => "description",
            StandardTag::TrackNumber(_) => "track",
            StandardTag::DiscNumber(_) => "disc",
            StandardTag::Encoder(_) => "encoder",
            StandardTag::Language(_) => "language",
            StandardTag::ReleaseDate(_)
            | StandardTag::RecordingDate(_)
            | StandardTag::OriginalReleaseDate(_)
            | StandardTag::TaggingDate(_)
            | StandardTag::ReleaseYear(_) => "date",
            _ => tag
                .raw
                .key
                .split_once('@')
                .map_or(&*tag.raw.key, |(_, key)| key),
        };
        return key.to_ascii_lowercase();
    }
    tag.raw
        .key
        .split_once('@')
        .map_or(&*tag.raw.key, |(_, key)| key)
        .to_ascii_lowercase()
}

/// Matroska puts the segment title in `Info/Title`, which Symphonia does not
/// surface as a tag. Read that one UTF-8 element from the file prefix.
fn mkv_title(path: &Path) -> Option<String> {
    let Ok(mut file) = File::open(path) else {
        return None;
    };
    let mut bytes = Vec::new();
    file.by_ref()
        .take(1024 * 1024)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() < 4 || bytes[..4] != [0x1a, 0x45, 0xdf, 0xa3] {
        return None;
    }
    for pos in 0..bytes.len().saturating_sub(2) {
        if bytes[pos] != 0x7b || bytes[pos + 1] != 0xa9 {
            continue;
        }
        let first = *bytes.get(pos + 2)?;
        if first == 0 {
            continue;
        }
        let width = first.leading_zeros() as usize + 1;
        if width > 8 || pos + 2 + width > bytes.len() {
            continue;
        }
        let mut size = (first & (0xff >> width)) as u64;
        for byte in &bytes[pos + 3..pos + 2 + width] {
            size = size.checked_mul(256)?.checked_add(*byte as u64)?;
        }
        let start = pos + 2 + width;
        let end = start.checked_add(size as usize)?;
        if end > bytes.len() || size == 0 {
            continue;
        }
        let title = std::str::from_utf8(&bytes[start..end]).ok()?;
        let title = title.trim_end_matches('\0').trim();
        if !title.is_empty() {
            return Some(title.to_owned());
        }
    }
    None
}

/// GOP preroll window for finding a keyframe before the target.
const SEEK_PREROLL_SECONDS: f64 = 16.0;
/// Guard against a demuxer that keeps returning packets without advancing.
const MAX_SEEK_PACKETS: usize = 200_000;
const SEEK_EPSILON_SECONDS: f64 = 1e-4;
/// Keep a few decoded outputs buffered so display-order PTS can be emitted in
/// ascending order even when packets arrive in decode order.
const OUTPUT_LOOKAHEAD: usize = 32;

/// What `MediaFile::seek` landed on. `actual_seconds` is the PTS of the first
/// output returned after the seek, never the keyframe used for preroll.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SeekOutcome {
    pub target_seconds: f64,
    pub actual_seconds: f64,
    pub track_id: u32,
    pub packets_discarded: usize,
    pub packets_after_seek: usize,
    /// Preroll frames/blocks decoded and discarded before the target.
    pub preroll_frames_discarded: usize,
    /// False when the exact target was not decodable and the first later
    /// output was returned instead.
    pub exact: bool,
    pub first_video_pts: Option<i64>,
    pub first_audio_pts: Option<i64>,
}

pub struct MediaFile {
    path: String,
    format: Box<dyn FormatReader>,
    tracks: Vec<Track>,
    chapters: Vec<MediaChapter>,
    duration_seconds: Option<f64>,
    rotation: i32,
    tags: Vec<(String, String)>,
    decoders: MediaDecoders,
    pending_output: VecDeque<MediaOutput>,
    seek_target: Option<f64>,
    decoder_flushed: bool,
}

impl MediaFile {
    pub fn open(path: &str) -> Result<Self, MediaError> {
        let file = File::open(path)?;
        let mss = MediaSourceStream::new(Box::new(file), Default::default());
        let mut hint = Hint::new();
        if let Some(ext) = Path::new(path).extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }
        let mut format = symphonia::default::get_probe()
            .probe(
                &hint,
                mss,
                FormatOptions::default(),
                MetadataOptions::default(),
            )
            .map_err(|e| MediaError::Container(e.to_string()))?;
        let duration_seconds = media_duration(&*format);
        let mut tags: Vec<(String, String)> = {
            let mut metadata = format.metadata();
            let _ = metadata.skip_to_latest();
            let revision = metadata.current();
            revision
                .map(|revision| {
                    revision
                        .media
                        .tags
                        .iter()
                        .chain(
                            revision
                                .per_track
                                .iter()
                                .flat_map(|track| track.metadata.tags.iter()),
                        )
                        .map(|tag| (tag_key(tag), tag.raw.value.to_string()))
                        .collect()
                })
                .unwrap_or_default()
        };
        if !tags.iter().any(|(key, _)| key == "title") {
            if let Some(title) = mkv_title(Path::new(path)) {
                tags.push(("title".to_owned(), title));
            }
        }
        let mut chapters = format
            .chapters()
            .map(chapter::from_group)
            .unwrap_or_default();
        if chapters.is_empty() {
            chapters = chapter::mp4_chapters(Path::new(path));
        }
        finalize_chapter_ends(&mut chapters, duration_seconds);
        let mut tracks = Vec::new();
        for t in format.tracks() {
            tracks.push(build_track(t));
        }
        let decoders = MediaDecoders::new(&tracks)?;
        Ok(Self {
            path: path.to_owned(),
            format,
            tracks,
            chapters,
            duration_seconds,
            rotation: mp4_rotation(Path::new(path)),
            tags,
            decoders,
            pending_output: VecDeque::new(),
            seek_target: None,
            decoder_flushed: false,
        })
    }

    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    pub fn chapters(&self) -> &[MediaChapter] {
        &self.chapters
    }

    /// Duration in seconds when the container declares one.
    pub fn duration_seconds(&self) -> Option<f64> {
        self.duration_seconds
    }

    /// Media-level tag key/value pairs, in container order. No process is run.
    pub fn tags(&self) -> &[(String, String)] {
        &self.tags
    }

    /// Display rotation declared by the container, in degrees.
    pub fn rotation(&self) -> i32 {
        self.rotation
    }

    /// Raw packets, unchanged from the original sequential API. After a seek
    /// these start at/after the target; use `next_output` for decoded frames.
    pub fn next_packet(&mut self) -> Result<Option<Packet>, MediaError> {
        match self.format.next_packet() {
            Ok(Some(p)) => Ok(Some(Packet {
                track_id: p.track_id,
                pts: p.pts.get(),
                duration: p.dur.get(),
                data: p.data.into_vec(),
            })),
            Ok(None) => Ok(None),
            Err(e) => Err(map_container_error(&e)),
        }
    }

    fn is_before_seek_target(&self, output: &MediaOutput) -> bool {
        let Some(target) = self.seek_target else {
            return false;
        };
        let tick = seconds_per_tick(output.track_id(), &self.tracks);
        if tick <= 0.0 {
            return false;
        }
        let end = match output {
            MediaOutput::Video(f) => f.pts as f64 + f.duration.max(1) as f64,
            MediaOutput::Audio(b) => {
                b.pts as f64 + b.frames as f64 / b.sample_rate.max(1) as f64 / tick
            }
        };
        end * tick <= target + SEEK_EPSILON_SECONDS
    }

    /// Next decoded video frame or audio block with a PTS, in ascending PTS
    /// order. A few outputs stay buffered to absorb decode-order reordering.
    pub fn next_output(&mut self) -> Result<Option<MediaOutput>, MediaError> {
        loop {
            let ready = self.pending_output.len() >= OUTPUT_LOOKAHEAD
                || (self.decoder_flushed && !self.pending_output.is_empty());
            if ready {
                let tracks = &self.tracks;
                let idx = self
                    .pending_output
                    .iter()
                    .enumerate()
                    .min_by(|(_, a), (_, b)| {
                        let sa = a.pts() as f64 * seconds_per_tick(a.track_id(), tracks);
                        let sb = b.pts() as f64 * seconds_per_tick(b.track_id(), tracks);
                        sa.total_cmp(&sb)
                    })
                    .map(|(idx, _)| idx)
                    .unwrap();
                return Ok(self.pending_output.remove(idx));
            }
            let packet = match self.format.next_packet() {
                Ok(Some(p)) => p,
                Ok(None) => {
                    if self.decoder_flushed {
                        return Ok(None);
                    }
                    self.decoder_flushed = true;
                    let mut outputs = self.decoders.flush();
                    let video_track = self
                        .tracks
                        .iter()
                        .find(|t| matches!(t.kind, TrackKind::Video))
                        .map(|t| t.id)
                        .unwrap_or(0);
                    for output in &mut outputs {
                        set_track_id(output, video_track);
                    }
                    for output in outputs {
                        if !self.is_before_seek_target(&output) {
                            self.pending_output.push_back(output);
                        }
                    }
                    continue;
                }
                Err(e) => return Err(map_container_error(&e)),
            };
            let packet = Packet {
                track_id: packet.track_id,
                pts: packet.pts.get(),
                duration: packet.dur.get(),
                data: packet.data.into_vec(),
            };
            let mut outputs = self.decoders.decode_packet(&packet)?;
            for output in &mut outputs {
                set_track_id(output, packet.track_id);
            }
            for output in outputs {
                if !self.is_before_seek_target(&output) {
                    self.pending_output.push_back(output);
                }
            }
        }
    }

    /// Drain decoder delay/DPB at end of stream.
    pub fn decoder_flush(&mut self) -> Vec<MediaOutput> {
        let mut outputs = self.decoders.flush();
        for output in &mut outputs {
            let track_id = output.track_id();
            set_track_id(output, track_id);
        }
        outputs
    }

    /// Seek to `position_seconds`, resetting decoders and pruning preroll so
    /// the first output is at/after the target. Rejects NaN, infinite, negative
    /// and out-of-range positions.
    pub fn seek(&mut self, position_seconds: f64) -> Result<SeekOutcome, MediaError> {
        if !position_seconds.is_finite() || position_seconds < 0.0 {
            return Err(MediaError::Seek(format!(
                "invalid position {position_seconds}"
            )));
        }
        if let Some(duration) = self.duration_seconds {
            if position_seconds > duration + SEEK_EPSILON_SECONDS {
                return Err(MediaError::Seek(format!(
                    "position {position_seconds} exceeds duration {duration}"
                )));
            }
        }
        if let Ok(outcome) = self.seek_inner(position_seconds) {
            return Ok(outcome);
        }
        // Symphonia's isomp4 reader can lose atom sync after end-of-stream.
        // Rebuild the reader once, then repeat the same accurate seek.
        self.reopen()?;
        self.seek_inner(position_seconds)
    }

    fn reopen(&mut self) -> Result<(), MediaError> {
        let fresh = MediaFile::open(&self.path)?;
        self.format = fresh.format;
        self.tracks = fresh.tracks;
        self.duration_seconds = fresh.duration_seconds;
        self.decoders = fresh.decoders;
        self.pending_output.clear();
        self.decoder_flushed = false;
        Ok(())
    }

    fn seek_inner(&mut self, position_seconds: f64) -> Result<SeekOutcome, MediaError> {
        let time = Time::try_from_secs_f64(position_seconds)
            .ok_or_else(|| MediaError::Seek("position out of range".into()))?;
        self.pending_output.clear();
        self.seek_target = Some(position_seconds);
        self.decoder_flushed = false;

        // Accurate seek to the requested target, as required by the demuxer API.
        let target_seek = self
            .format
            .seek(
                SeekMode::Accurate,
                SeekTo::Time {
                    time,
                    track_id: None,
                },
            )
            .map_err(|e| MediaError::Seek(e.to_string()))?;

        // Symphonia readers (notably MKV) cannot seek backwards from the
        // current read position. Rebuild the reader so the preroll seek always
        // starts at the beginning of the stream.
        self.reopen()?;
        let preroll = (position_seconds - SEEK_PREROLL_SECONDS).max(0.0);
        let preroll_time = Time::try_from_secs_f64(preroll)
            .ok_or_else(|| MediaError::Seek("preroll position out of range".into()))?;
        self.format
            .seek(
                SeekMode::Accurate,
                SeekTo::Time {
                    time: preroll_time,
                    track_id: Some(target_seek.track_id),
                },
            )
            .map_err(|e| MediaError::Seek(e.to_string()))?;
        self.decoders.reset_all()?;
        if let Some(outcome) = self.collect_seek_outputs(target_seek.track_id, position_seconds)? {
            return Ok(outcome);
        }
        // No keyframe inside the preroll window (long GOP): restart at 0.
        self.reopen()?;
        self.format
            .seek(
                SeekMode::Accurate,
                SeekTo::Time {
                    time: Time::ZERO,
                    track_id: Some(target_seek.track_id),
                },
            )
            .map_err(|e| MediaError::Seek(e.to_string()))?;
        self.decoders.reset_all()?;
        self.collect_seek_outputs(target_seek.track_id, position_seconds)?
            .ok_or_else(|| MediaError::Seek("no keyframe before target".into()))
    }

    /// Decode from the preroll keyframe past the target, discarding every
    /// output that ends at or before it. Keeps a small sorted lookahead so the
    /// first returned PTS is the true first output at/after the target.
    fn collect_seek_outputs(
        &mut self,
        seek_track_id: u32,
        target_seconds: f64,
    ) -> Result<Option<SeekOutcome>, MediaError> {
        let tracks = &self.tracks;
        let format = &mut self.format;
        let decoders = &mut self.decoders;
        let mut packets_discarded = 0usize;
        let mut packets_after_seek = 0usize;
        let mut preroll_frames_discarded = 0usize;
        let mut started = false;
        let mut packets_after_target = 0usize;
        let mut eof = false;
        let mut collected: Vec<MediaOutput> = Vec::new();
        let keep = |output: MediaOutput,
                    collected: &mut Vec<MediaOutput>,
                    tracks: &[Track],
                    preroll_frames_discarded: &mut usize| {
            match output {
                MediaOutput::Video(frame) => {
                    let tick = seconds_per_tick(frame.track_id, tracks);
                    let end = frame.pts as f64 + frame.duration.max(1) as f64;
                    if tick > 0.0 && end * tick <= target_seconds + SEEK_EPSILON_SECONDS {
                        *preroll_frames_discarded += 1;
                        return;
                    }
                    collected.push(MediaOutput::Video(frame));
                }
                MediaOutput::Audio(block) => {
                    let tick = seconds_per_tick(block.track_id, tracks);
                    let duration_ticks = if tick > 0.0 && block.sample_rate > 0 {
                        (block.frames as f64 / block.sample_rate as f64 / tick).round() as u64
                    } else {
                        0
                    };
                    let end = block.pts as f64 + duration_ticks as f64;
                    if tick > 0.0 && end * tick <= target_seconds + SEEK_EPSILON_SECONDS {
                        *preroll_frames_discarded += 1;
                        return;
                    }
                    let mut block = block;
                    if tick > 0.0 && block.pts as f64 * tick < target_seconds {
                        trim_audio_to(&mut block, target_seconds, tick);
                    }
                    collected.push(MediaOutput::Audio(block));
                }
            }
        };

        for _ in 0..MAX_SEEK_PACKETS {
            let p = match format.next_packet() {
                Ok(Some(p)) => p,
                Ok(None) => {
                    eof = true;
                    break;
                }
                Err(e) => return Err(map_container_error(&e)),
            };
            let seconds = packet_seconds(p.track_id, p.pts.get(), tracks);
            if !started {
                if p.track_id == seek_track_id
                    && seconds <= target_seconds + SEEK_EPSILON_SECONDS
                    && is_seek_keyframe(p.track_id, &p.data, tracks)
                {
                    started = true;
                } else {
                    packets_discarded += 1;
                    continue;
                }
            }
            packets_after_seek += 1;
            let packet = Packet {
                track_id: p.track_id,
                pts: p.pts.get(),
                duration: p.dur.get(),
                data: p.data.into_vec(),
            };
            let outputs = decoders.decode_packet(&packet)?;
            for mut output in outputs {
                set_track_id(&mut output, packet.track_id);
                keep(
                    output,
                    &mut collected,
                    tracks,
                    &mut preroll_frames_discarded,
                );
            }
            if p.track_id == seek_track_id && seconds >= target_seconds - SEEK_EPSILON_SECONDS {
                packets_after_target += 1;
            }
            if packets_after_target > 0 && collected.len() >= OUTPUT_LOOKAHEAD {
                break;
            }
        }

        if eof && started {
            for mut output in decoders.flush() {
                set_track_id(&mut output, seek_track_id);
                keep(
                    output,
                    &mut collected,
                    tracks,
                    &mut preroll_frames_discarded,
                );
            }
        }

        if !started || collected.is_empty() {
            return Ok(None);
        }
        collected.sort_by(|a, b| {
            let sa = a.pts() as f64 * seconds_per_tick(a.track_id(), tracks);
            let sb = b.pts() as f64 * seconds_per_tick(b.track_id(), tracks);
            sa.total_cmp(&sb)
        });
        let tick = seconds_per_tick(collected[0].track_id(), tracks);
        let actual_seconds = collected[0].pts() as f64 * tick;
        let exact = actual_seconds <= target_seconds + SEEK_EPSILON_SECONDS;
        let outcome = SeekOutcome {
            target_seconds,
            actual_seconds,
            track_id: collected[0].track_id(),
            packets_discarded,
            packets_after_seek,
            preroll_frames_discarded,
            exact,
            first_video_pts: collected.iter().find_map(|o| match o {
                MediaOutput::Video(f) => Some(f.pts),
                _ => None,
            }),
            first_audio_pts: collected.iter().find_map(|o| match o {
                MediaOutput::Audio(b) => Some(b.pts),
                _ => None,
            }),
        };
        self.pending_output.extend(collected);
        Ok(Some(outcome))
    }
}

fn set_track_id(output: &mut MediaOutput, track_id: u32) {
    match output {
        MediaOutput::Video(frame) => frame.track_id = track_id,
        MediaOutput::Audio(block) => block.track_id = track_id,
    }
}

/// Drop leading samples so the block starts at the target. AAC decoder delay
/// stays intact because the block is trimmed, not re-created.
fn trim_audio_to(block: &mut crate::frame::AudioBlock, target_seconds: f64, tick: f64) {
    let skip_ticks = ((target_seconds - block.pts as f64 * tick) / tick)
        .round()
        .max(0.0) as usize;
    let skip_frames = ((skip_ticks as f64 * tick) * block.sample_rate as f64).round() as usize;
    let skip_frames = skip_frames.min(block.frames);
    if skip_frames == 0 {
        return;
    }
    let channels = block.channels.max(1) as usize;
    block.samples.drain(..skip_frames * channels);
    block.frames -= skip_frames;
    block.pts += skip_ticks as i64;
}

fn packet_seconds(track_id: u32, pts: i64, tracks: &[Track]) -> f64 {
    pts as f64 * seconds_per_tick(track_id, tracks)
}

fn seconds_per_tick(track_id: u32, tracks: &[Track]) -> f64 {
    tracks
        .iter()
        .find(|t| t.id == track_id)
        .and_then(|t| t.time_base)
        .map(|(n, d)| n as f64 / d as f64)
        .unwrap_or(0.0)
}

fn is_seek_keyframe(track_id: u32, data: &[u8], tracks: &[Track]) -> bool {
    let Some(track) = tracks.iter().find(|t| t.id == track_id) else {
        return true;
    };
    if !matches!(track.kind, TrackKind::Video) {
        return true;
    }
    let syntax = match track.codec.as_str() {
        "h264" => NalSyntax::H264,
        "hevc" => NalSyntax::H265,
        _ => return true,
    };
    let format = track.bitstream_format.unwrap_or(BitstreamFormat::AnnexB);
    bitstream::is_keyframe_packet(data, format, syntax)
}

fn media_duration(format: &dyn FormatReader) -> Option<f64> {
    let info = format.media_info();
    if let (Some(tb), Some(duration)) = (info.time_base, info.duration) {
        if let Some(time) = tb.calc_duration(duration) {
            return Some(time.as_secs_f64());
        }
    }
    format
        .tracks()
        .iter()
        .filter_map(|t| {
            let tb = t.time_base?;
            let duration = t.duration?;
            tb.calc_duration(duration).map(|d| d.as_secs_f64())
        })
        .fold(None::<f64>, |best, seconds| {
            Some(best.map_or(seconds, |b| b.max(seconds)))
        })
}

fn finalize_chapter_ends(chapters: &mut [MediaChapter], duration: Option<f64>) {
    for index in 0..chapters.len() {
        let next = chapters.get(index + 1).map(|chapter| chapter.start);
        let fallback = next.or(duration).unwrap_or(chapters[index].start);
        let end = chapters[index]
            .end
            .filter(|end| end.is_finite() && *end > chapters[index].start)
            .unwrap_or(fallback);
        chapters[index].end = Some(end.max(chapters[index].start));
    }
}

fn map_container_error(e: &SymError) -> MediaError {
    match e {
        SymError::IoError(_)
        | SymError::LimitError(_)
        | SymError::Unsupported(_)
        | SymError::ResetRequired => MediaError::ContainerFatal(e.to_string()),
        _ => MediaError::Container(e.to_string()),
    }
}

fn video_bitstream_format(
    codec: &symphonia::core::codecs::video::VideoCodecParameters,
    extra: Option<&[u8]>,
) -> Option<BitstreamFormat> {
    let data = extra?;
    if crate::bitstream::contains_start_code(data) {
        return Some(BitstreamFormat::AnnexB);
    }
    let length = if codec.codec == symphonia::core::codecs::video::well_known::CODEC_ID_H264 {
        crate::bitstream::parse_avcc(data).ok()?.0
    } else if codec.codec == symphonia::core::codecs::video::well_known::CODEC_ID_HEVC {
        crate::bitstream::parse_hvcc(data).ok()?.0
    } else {
        return None;
    };
    Some(BitstreamFormat::LengthPrefixed(
        NalLengthSize::from_bytes(length).ok()?,
    ))
}

fn build_track(t: &symphonia::core::formats::Track) -> Track {
    let mut kind = TrackKind::Other;
    let mut codec = String::new();
    let mut width = None;
    let mut height = None;
    let mut sample_rate = None;
    let mut channels = None;
    let mut extra_data = None;
    match &t.codec_params {
        Some(CodecParameters::Video(v)) => {
            kind = TrackKind::Video;
            codec = if v.codec == symphonia::core::codecs::video::well_known::CODEC_ID_H264 {
                "h264".into()
            } else if v.codec == symphonia::core::codecs::video::well_known::CODEC_ID_HEVC {
                "hevc".into()
            } else {
                format!("{:?}", v.codec)
            };
            width = v.width;
            height = v.height;
            if let Some(ed) = v.extra_data.first() {
                extra_data = Some(ed.data.to_vec());
            }
        }
        Some(CodecParameters::Audio(a)) => {
            kind = TrackKind::Audio;
            codec = if a.codec == symphonia::core::codecs::audio::well_known::CODEC_ID_AAC {
                "aac".into()
            } else {
                format!("{:?}", a.codec)
            };
            sample_rate = a.sample_rate;
            channels = a.channels.as_ref().map(|c| c.count() as u16);
            extra_data = a.extra_data.as_ref().map(|b| b.to_vec());
        }
        Some(CodecParameters::Subtitle(_)) => {
            kind = TrackKind::Subtitle;
        }
        None => {}
        _ => {}
    }
    let time_base = t.time_base.map(|tb| (tb.numer.get(), tb.denom.get()));
    let bitstream_format = if matches!(kind, TrackKind::Video) {
        match &t.codec_params {
            Some(CodecParameters::Video(v)) => video_bitstream_format(v, extra_data.as_deref()),
            _ => None,
        }
    } else {
        None
    };
    Track {
        id: t.id,
        kind,
        codec,
        width,
        height,
        sample_rate,
        channels,
        time_base,
        extra_data,
        bitstream_format,
    }
}

#[cfg(test)]
mod tests {
    use super::{mp4_rotation, MediaFile};
    use std::fs;
    use std::path::Path;

    fn box_bytes(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut bytes = (payload.len() as u32 + 8).to_be_bytes().to_vec();
        bytes.extend_from_slice(kind);
        bytes.extend_from_slice(payload);
        bytes
    }

    fn box64_bytes(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut bytes = 1u32.to_be_bytes().to_vec();
        bytes.extend_from_slice(kind);
        bytes.extend_from_slice(&(payload.len() as u64 + 16).to_be_bytes());
        bytes.extend_from_slice(payload);
        bytes
    }

    fn tkhd_payload(version: u8, rotated: bool) -> Vec<u8> {
        let prefix = if version == 1 { 52 } else { 40 };
        let mut payload = vec![0u8; prefix + 36];
        payload[0] = version;
        let matrix = prefix;
        let (a, b) = if rotated {
            (0u32, 0xffff_0000u32)
        } else {
            (0x0001_0000u32, 0u32)
        };
        payload[matrix..matrix + 4].copy_from_slice(&a.to_be_bytes());
        payload[matrix + 4..matrix + 8].copy_from_slice(&b.to_be_bytes());
        payload[matrix + 32..matrix + 36].copy_from_slice(&0x4000_0000u32.to_be_bytes());
        payload
    }

    fn temp_file(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "nova-{}-{}-{}.mp4",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::write(&path, bytes).expect("write synthetic MP4");
        path
    }

    #[test]
    fn mp4_rotation_finds_late_large_moov_and_64bit_tkhd_with_ffprobe_sign() {
        let ftyp = box_bytes(b"ftyp", b"isom\0\0\0\0");
        let tkhd = box64_bytes(b"tkhd", &tkhd_payload(1, true));
        let trak = box_bytes(b"trak", &tkhd);
        let moov = box_bytes(b"moov", &trak);
        let mdat = box_bytes(b"mdat", &vec![0u8; 9 * 1024 * 1024]);
        let mut bytes = ftyp.clone();
        bytes.extend_from_slice(&mdat);
        bytes.extend_from_slice(&moov);
        let path = temp_file("tkhd-late", &bytes);
        assert_eq!(mp4_rotation(&path), 90, "matrix sign must match ffprobe");

        let identity = box_bytes(b"tkhd", &tkhd_payload(0, false));
        let plain = [
            ftyp.clone(),
            box_bytes(b"moov", &box_bytes(b"trak", &identity)),
        ]
        .concat();
        let path = temp_file("tkhd-id", &plain);
        assert_eq!(mp4_rotation(&path), 0);
    }

    #[test]
    fn container_tags_are_read_without_a_tool_process() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../nova-media-playback/tests/data/nova_71.mp4"
        );
        let media = MediaFile::open(path).expect("tagged fixture");
        assert!(
            media
                .tags()
                .iter()
                .any(|(key, value)| key == "encoder" && value.contains("Lavf")),
            "container tags were not read: {:?}",
            media.tags()
        );
    }

    #[test]
    fn tagged_mkv_mp3_and_m4a_normalize_to_aliases() {
        for name in ["tagged.mkv", "tagged.mp3", "tagged.m4a"] {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/data")
                .join(name);
            let media = MediaFile::open(path.to_str().expect("UTF-8 fixture path"))
                .unwrap_or_else(|error| panic!("open {name}: {error}"));
            let tags = media.tags();
            for (key, value) in [
                ("title", "Rust Probe Title"),
                ("artist", "Rust Probe Artist"),
                ("album", "Rust Probe Album"),
            ] {
                assert!(
                    tags.iter().any(|(k, v)| k == key && v == value),
                    "{name} missing {key}={value}: {tags:?}"
                );
            }
        }
    }
}

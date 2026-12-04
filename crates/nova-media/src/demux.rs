use std::collections::VecDeque;
use std::fs::File;
use std::path::Path;
use std::sync::Arc;

use symphonia::core::codecs::subtitle::well_known as subtitle_ids;
use symphonia::core::codecs::CodecParameters;
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::{probe::Hint, FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::Time;

use crate::bitstream::{self, BitstreamFormat, NalLengthSize, NalSyntax};
use crate::chapter::{self, MediaChapter};
use crate::error::MediaError;
use crate::frame::{MediaDecoders, MediaOutput};
use crate::packet::Packet;
use crate::track::{Track, TrackKind};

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
    path: Option<String>,
    /// Rebuilds the reader when a seek needs a fresh demuxer (no path to reopen).
    reopen: Option<Arc<dyn Fn() -> Result<Self, MediaError> + Send + Sync>>,
    format: Box<dyn FormatReader>,
    tracks: Vec<Track>,
    chapters: Vec<MediaChapter>,
    duration_seconds: Option<f64>,
    decoders: MediaDecoders,
    /// Only this track's audio packets are decoded. Video is never filtered.
    selected_audio_track: Option<u32>,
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
        Self::from_stream(mss, hint, Some(Path::new(path)), None)
    }

    /// Open from any seekable Symphonia source, such as a growing file.
    /// `reopen` must produce a fresh reader over the same source; seeks rebuild
    /// the demuxer and need it.
    pub fn open_source(
        source: Box<dyn symphonia::core::io::MediaSource>,
        extension: Option<&str>,
        reopen: Arc<dyn Fn() -> Result<Self, MediaError> + Send + Sync>,
    ) -> Result<Self, MediaError> {
        let mut hint = Hint::new();
        if let Some(extension) = extension {
            hint.with_extension(extension);
        }
        Self::from_stream(
            MediaSourceStream::new(source, Default::default()),
            hint,
            None,
            Some(reopen),
        )
    }

    fn from_stream(
        mss: MediaSourceStream<'static>,
        hint: Hint,
        path: Option<&Path>,
        reopen: Option<Arc<dyn Fn() -> Result<Self, MediaError> + Send + Sync>>,
    ) -> Result<Self, MediaError> {
        let format = symphonia::default::get_probe()
            .probe(
                &hint,
                mss,
                FormatOptions::default(),
                MetadataOptions::default(),
            )
            .map_err(|e| MediaError::Container(e.to_string()))?;
        let duration_seconds = media_duration(&*format);
        let mut chapters = format
            .chapters()
            .map(chapter::from_group)
            .unwrap_or_default();
        if chapters.is_empty() {
            if let Some(path) = path {
                chapters = chapter::mp4_chapters(path);
            }
        }
        finalize_chapter_ends(&mut chapters, duration_seconds);
        let mut tracks = Vec::new();
        for t in format.tracks() {
            tracks.push(build_track(t));
        }
        let decoders = MediaDecoders::new(&tracks)?;
        let selected_audio_track = tracks
            .iter()
            .find(|t| matches!(t.kind, TrackKind::Audio) && decoders.has_audio(t.id))
            .map(|t| t.id);
        Ok(Self {
            path: path.map(|path| path.to_string_lossy().into_owned()),
            reopen,
            format,
            tracks,
            chapters,
            duration_seconds,
            decoders,
            selected_audio_track,
            pending_output: VecDeque::new(),
            seek_target: None,
            decoder_flushed: false,
        })
    }

    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    /// All audio tracks with the container's language/channel/rate metadata.
    pub fn audio_tracks(&self) -> Vec<Track> {
        self.tracks
            .iter()
            .filter(|t| matches!(t.kind, TrackKind::Audio))
            .cloned()
            .collect()
    }

    pub fn selected_audio_track(&self) -> Option<u32> {
        self.selected_audio_track
    }

    /// Decode only `id`, dropping any already-buffered audio from the previous
    /// track. The AAC decoder is reset so no overlap samples bleed into the new
    /// track. Video, chapters, and seek state are left untouched.
    pub fn select_audio_track(&mut self, id: u32) -> Result<(), MediaError> {
        if !self
            .tracks
            .iter()
            .any(|t| t.id == id && matches!(t.kind, TrackKind::Audio))
        {
            return Err(MediaError::Unsupported(format!("no audio track {id}")));
        }
        if !self.decoders.has_audio(id) {
            return Err(MediaError::Unsupported(format!(
                "audio track {id} has no supported decoder"
            )));
        }
        self.decoders.reset_audio()?;
        self.selected_audio_track = Some(id);
        self.pending_output
            .retain(|output| !matches!(output, MediaOutput::Audio(_)));
        Ok(())
    }

    pub fn chapters(&self) -> &[MediaChapter] {
        &self.chapters
    }

    /// Duration in seconds when the container declares one.
    pub fn duration_seconds(&self) -> Option<f64> {
        self.duration_seconds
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
            if is_ignored_audio(packet.track_id, &self.tracks, self.selected_audio_track) {
                continue;
            }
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
        let selected = self.selected_audio_track;
        let fresh = match self.reopen.as_ref() {
            Some(reopen) => reopen()?,
            None => {
                let path = self
                    .path
                    .as_deref()
                    .ok_or_else(|| MediaError::Seek("cannot reopen source".into()))?;
                MediaFile::open(path)?
            }
        };
        self.format = fresh.format;
        self.tracks = fresh.tracks;
        self.duration_seconds = fresh.duration_seconds;
        self.decoders = fresh.decoders;
        // A fresh reader means fresh decoders; keep the user's choice instead
        // of silently reverting to the first track on every seek.
        self.selected_audio_track = if selected.is_some_and(|id| self.decoders.has_audio(id)) {
            selected
        } else {
            fresh.selected_audio_track
        };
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
            if is_ignored_audio(p.track_id, tracks, self.selected_audio_track) {
                continue;
            }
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

/// Packets of an unselected audio track are never decoded; this is what keeps
/// two audio tracks from being mixed into one output stream.
fn is_ignored_audio(track_id: u32, tracks: &[Track], selected: Option<u32>) -> bool {
    tracks
        .iter()
        .any(|t| t.id == track_id && matches!(t.kind, TrackKind::Audio))
        && Some(track_id) != selected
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

fn subtitle_codec(codec: symphonia::core::codecs::subtitle::SubtitleCodecId) -> &'static str {
    let known = [
        (subtitle_ids::CODEC_ID_MOV_TEXT, "mov_text"),
        (subtitle_ids::CODEC_ID_SRT, "srt"),
        (subtitle_ids::CODEC_ID_ASS, "ass"),
        (subtitle_ids::CODEC_ID_SSA, "ssa"),
        (subtitle_ids::CODEC_ID_TEXT_UTF8, "utf8"),
        (subtitle_ids::CODEC_ID_WEBVTT, "webvtt"),
        (subtitle_ids::CODEC_ID_BMP, "bmp"),
        (subtitle_ids::CODEC_ID_VOBSUB, "vobsub"),
        (subtitle_ids::CODEC_ID_DVBSUB, "dvbsub"),
        (subtitle_ids::CODEC_ID_HDMV_PGS, "hdmv_pgs"),
        (subtitle_ids::CODEC_ID_HDMV_TEXTST, "hdmv_textst"),
    ];
    known
        .iter()
        .find_map(|(id, name)| (*id == codec).then_some(*name))
        .unwrap_or("subtitle")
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
        Some(CodecParameters::Subtitle(s)) => {
            kind = TrackKind::Subtitle;
            codec = subtitle_codec(s.codec).into();
            // Matroska puts the ASS script header (including `Format:`) here.
            extra_data = s.extra_data.as_ref().map(|data| data.to_vec());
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
        language: t.language.clone(),
        width,
        height,
        sample_rate,
        channels,
        time_base,
        extra_data,
        bitstream_format,
    }
}

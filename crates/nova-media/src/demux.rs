use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;

use nova_source::ByteSource;
use symphonia::core::codecs::audio::well_known as audio_ids;
use symphonia::core::codecs::subtitle::well_known as subtitle_ids;
use symphonia::core::codecs::video::well_known as video_ids;
use symphonia::core::codecs::CodecParameters;
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::{
    probe::Hint, FormatOptions, FormatReader, SeekMode, SeekTo, TrackFlags,
};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::Time;

use crate::bitstream::{self, BitstreamFormat, NalLengthSize, NalSyntax};
use crate::chapter::{self, MediaChapter};
use crate::error::MediaError;
use crate::frame::{MediaDecoders, MediaOutput};
use crate::packet::Packet;
use crate::subtitle::{self, SubtitleTrack};
use crate::track::{Track, TrackKind};

/// GOP preroll window for finding a keyframe before the target on video streams.
const SEEK_PREROLL_SECONDS: f64 = 16.0;
/// Smaller preroll window for compressed audio-only streams (MP3/Vorbis/AAC/FLAC).
const AUDIO_ONLY_PREROLL_SECONDS: f64 = 0.5;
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

/// Alias for [`MediaFile`] supporting both local paths and seekable
/// [`nova_source::ByteSource`] streams (`HttpRangeSource`, `GrowingFileSource`,
/// `BufferedByteSource`, `HlsSegmentSource`, etc.).
pub type MediaSession = MediaFile;

/// Bridges any shared [`nova_source::ByteSource`] into Symphonia 0.6's
/// [`MediaSource`] trait so network, growing-file, HLS, and buffered sources
/// feed directly into the pure-Rust demuxer and decoders.
struct ByteSourceMediaSource {
    source: Arc<dyn ByteSource>,
    position: u64,
}

impl ByteSourceMediaSource {
    fn new(source: Arc<dyn ByteSource>) -> Self {
        Self {
            source,
            position: 0,
        }
    }
}

impl Read for ByteSourceMediaSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let chunk_len = buf.len().min(nova_source::MAX_READ);
        let n = self.source.read_at(self.position, &mut buf[..chunk_len])?;
        let advanced = u64::try_from(n).map_err(|_| io::Error::other("read length overflow"))?;
        self.position = self
            .position
            .checked_add(advanced)
            .ok_or_else(|| io::Error::other("offset overflow"))?;
        Ok(n)
    }
}

impl Seek for ByteSourceMediaSource {
    fn seek(&mut self, target: SeekFrom) -> io::Result<u64> {
        let next = match target {
            SeekFrom::Start(offset) => offset,
            SeekFrom::Current(delta) => self
                .position
                .checked_add_signed(delta)
                .ok_or_else(|| io::Error::other("seek offset overflow"))?,
            SeekFrom::End(delta) => {
                let len = self.source.len().ok_or_else(|| {
                    io::Error::new(io::ErrorKind::Unsupported, "source length is unknown")
                })?;
                len.checked_add_signed(delta)
                    .ok_or_else(|| io::Error::other("seek offset overflow"))?
            }
        };
        self.position = next;
        Ok(next)
    }
}

impl MediaSource for ByteSourceMediaSource {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        self.source.len()
    }
}

type CustomSourceFactory =
    Arc<dyn Fn() -> Result<Box<dyn MediaSource>, MediaError> + Send + Sync + 'static>;

#[derive(Clone)]
enum MediaOrigin {
    LocalPath(String),
    ByteSource {
        source: Arc<dyn ByteSource>,
        hint: Option<String>,
    },
    Custom {
        hint: Option<String>,
        factory: CustomSourceFactory,
    },
}

pub struct MediaFile {
    origin: MediaOrigin,
    format: Box<dyn FormatReader>,
    tracks: Vec<Track>,
    chapters: Vec<MediaChapter>,
    duration_seconds: Option<f64>,
    decoders: MediaDecoders,
    /// Only this track's video packets are decoded when multiple video tracks exist.
    selected_video_track: Option<u32>,
    /// Only this track's audio packets are decoded. `None` when no audio track
    /// is decodable or audio has been explicitly disabled.
    selected_audio_track: Option<u32>,
    /// Explicit user disable so `reopen` during seeks keeps audio disabled.
    audio_disabled: bool,
    /// Active primary embedded subtitle track selection (if any).
    selected_subtitle_track: Option<u32>,
    /// Active secondary embedded subtitle track selection for dual subtitles.
    selected_secondary_subtitle_track: Option<u32>,
    pending_output: VecDeque<MediaOutput>,
    seek_target: Option<f64>,
    decoder_flushed: bool,
}

impl MediaFile {
    pub fn open(path: &str) -> Result<Self, MediaError> {
        Self::open_origin(MediaOrigin::LocalPath(path.to_owned()))
    }

    /// Open a pure-Rust demux/decode session from any seekable
    /// [`nova_source::ByteSource`] (`HttpRangeSource`, `GrowingFileSource`,
    /// `BufferedByteSource`, `HlsSegmentSource`, `FileSource`, etc.).
    ///
    /// `hint` is an optional container extension (e.g. `Some("mp4")` or
    /// `Some("mkv")`) passed to Symphonia's format probe.
    pub fn open_source(
        source: Box<dyn ByteSource>,
        hint: Option<&str>,
    ) -> Result<Self, MediaError> {
        Self::open_arc_source(Arc::from(source), hint)
    }

    /// Open a pure-Rust demux/decode session from a shared
    /// `Arc<dyn nova_source::ByteSource>`.
    pub fn open_arc_source(
        source: Arc<dyn ByteSource>,
        hint: Option<&str>,
    ) -> Result<Self, MediaError> {
        let normalized_hint = hint
            .map(|h| h.trim_start_matches('.').to_ascii_lowercase())
            .filter(|h| !h.is_empty());
        Self::open_origin(MediaOrigin::ByteSource {
            source,
            hint: normalized_hint,
        })
    }

    /// Open from a caller-supplied seekable Symphonia [`MediaSource`] factory.
    ///
    /// `hint` is the container extension used for probing. `factory` is called
    /// once at open and again on every accurate seek so the demuxer is rebuilt
    /// from a fresh reader positioned at zero.
    pub fn open_with_source<F>(hint: Option<String>, factory: F) -> Result<Self, MediaError>
    where
        F: Fn() -> Result<Box<dyn MediaSource>, MediaError> + Send + Sync + 'static,
    {
        let normalized_hint = hint
            .map(|h| h.trim_start_matches('.').to_ascii_lowercase())
            .filter(|h| !h.is_empty());
        Self::open_origin(MediaOrigin::Custom {
            hint: normalized_hint,
            factory: Arc::new(factory),
        })
    }

    fn open_origin(origin: MediaOrigin) -> Result<Self, MediaError> {
        let (media_source, hint_ext): (Box<dyn MediaSource>, Option<String>) = match &origin {
            MediaOrigin::LocalPath(path) => {
                let file = File::open(path)?;
                let ext = Path::new(path)
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(str::to_owned);
                (Box::new(file), ext)
            }
            MediaOrigin::ByteSource { source, hint } => (
                Box::new(ByteSourceMediaSource::new(Arc::clone(source))),
                hint.clone(),
            ),
            MediaOrigin::Custom { hint, factory } => ((factory)()?, hint.clone()),
        };
        let mss = MediaSourceStream::new(media_source, Default::default());
        let mut hint = Hint::new();
        if let Some(ext) = hint_ext.as_deref() {
            hint.with_extension(ext);
        }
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
            chapters = match &origin {
                MediaOrigin::LocalPath(path) => chapter::mp4_chapters(Path::new(path)),
                MediaOrigin::ByteSource { source, hint } => {
                    let looks_mp4 = hint
                        .as_deref()
                        .is_some_and(|h| matches!(h, "mp4" | "m4v" | "m4a" | "mov"))
                        || byte_source_has_mp4_magic(source.as_ref());
                    if looks_mp4 {
                        if let Some(len) = source.len() {
                            let mut reader = ByteSourceMediaSource::new(Arc::clone(source));
                            chapter::mp4_chapters_from_reader(&mut reader, len)
                        } else {
                            Vec::new()
                        }
                    } else {
                        Vec::new()
                    }
                }
                MediaOrigin::Custom { .. } => Vec::new(),
            };
        }
        finalize_chapter_ends(&mut chapters, duration_seconds);
        let mkv_titles = match &origin {
            MediaOrigin::LocalPath(path) => mkv_track_titles(Path::new(path)),
            MediaOrigin::ByteSource { source, .. } => mkv_track_titles_from_source(source.as_ref()),
            MediaOrigin::Custom { .. } => HashMap::new(),
        };
        let mut tracks = Vec::new();
        for t in format.tracks() {
            tracks.push(build_track(t, mkv_titles.get(&t.id).cloned()));
        }
        let decoders = MediaDecoders::new(&tracks)?;
        let selected_video_track = tracks
            .iter()
            .find(|t| {
                matches!(t.kind, TrackKind::Video) && t.is_default && decoders.has_video(t.id)
            })
            .or_else(|| {
                tracks
                    .iter()
                    .find(|t| matches!(t.kind, TrackKind::Video) && decoders.has_video(t.id))
            })
            .or_else(|| tracks.iter().find(|t| matches!(t.kind, TrackKind::Video)))
            .map(|t| t.id);
        let selected_audio_track = tracks
            .iter()
            .find(|t| {
                matches!(t.kind, TrackKind::Audio) && t.is_default && decoders.has_audio(t.id)
            })
            .or_else(|| {
                tracks
                    .iter()
                    .find(|t| matches!(t.kind, TrackKind::Audio) && decoders.has_audio(t.id))
            })
            .map(|t| t.id);
        let selected_subtitle_track = tracks
            .iter()
            .find(|t| matches!(t.kind, TrackKind::Subtitle) && t.is_forced)
            .or_else(|| {
                tracks
                    .iter()
                    .find(|t| matches!(t.kind, TrackKind::Subtitle) && t.is_default)
            })
            .map(|t| t.id);
        Ok(Self {
            origin,
            format,
            tracks,
            chapters,
            duration_seconds,
            decoders,
            selected_video_track,
            selected_audio_track,
            audio_disabled: false,
            selected_subtitle_track,
            selected_secondary_subtitle_track: None,
            pending_output: VecDeque::new(),
            seek_target: None,
            decoder_flushed: false,
        })
    }

    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    /// All video tracks with resolution, codec, language, title and flag metadata.
    pub fn video_tracks(&self) -> Vec<Track> {
        self.tracks
            .iter()
            .filter(|t| matches!(t.kind, TrackKind::Video))
            .cloned()
            .collect()
    }

    /// All audio tracks with the container's language/channel/rate metadata.
    pub fn audio_tracks(&self) -> Vec<Track> {
        self.tracks
            .iter()
            .filter(|t| matches!(t.kind, TrackKind::Audio))
            .cloned()
            .collect()
    }

    /// Audio tracks backed by an active pure-Rust decoder (`rusty_aac` or Symphonia).
    pub fn decodable_audio_tracks(&self) -> Vec<Track> {
        self.tracks
            .iter()
            .filter(|t| matches!(t.kind, TrackKind::Audio) && self.decoders.has_audio(t.id))
            .cloned()
            .collect()
    }

    /// All subtitle tracks declared by the container.
    pub fn subtitle_tracks(&self) -> Vec<Track> {
        self.tracks
            .iter()
            .filter(|t| matches!(t.kind, TrackKind::Subtitle))
            .cloned()
            .collect()
    }

    /// True when the container has at least one video track.
    pub fn has_video(&self) -> bool {
        self.tracks
            .iter()
            .any(|t| matches!(t.kind, TrackKind::Video))
    }

    /// True when the container has at least one decodable audio track.
    pub fn has_audio(&self) -> bool {
        self.tracks
            .iter()
            .any(|t| matches!(t.kind, TrackKind::Audio) && self.decoders.has_audio(t.id))
    }

    /// True for video-only containers (or containers whose audio tracks have no decoder).
    pub fn is_video_only(&self) -> bool {
        self.has_video() && !self.has_audio()
    }

    /// True for audio-only containers (FLAC, MP3, OGG, WAV, M4A, etc.).
    pub fn is_audio_only(&self) -> bool {
        !self.has_video() && self.has_audio()
    }

    pub fn selected_video_track(&self) -> Option<u32> {
        self.selected_video_track
    }

    /// Select which video track is decoded when a container holds multiple video streams.
    pub fn select_video_track(&mut self, id: u32) -> Result<(), MediaError> {
        if !self
            .tracks
            .iter()
            .any(|t| t.id == id && matches!(t.kind, TrackKind::Video))
        {
            return Err(MediaError::Unsupported(format!("no video track {id}")));
        }
        if !self.decoders.has_video(id) {
            return Err(MediaError::Unsupported(format!(
                "video track {id} has no supported decoder"
            )));
        }
        if self.selected_video_track == Some(id) {
            return Ok(());
        }
        self.decoders.reset_video()?;
        self.selected_video_track = Some(id);
        self.pending_output
            .retain(|output| !matches!(output, MediaOutput::Video(_)));
        Ok(())
    }

    pub fn selected_audio_track(&self) -> Option<u32> {
        self.selected_audio_track
    }

    /// Decode only `id`, dropping any already-buffered audio from the previous
    /// track. Audio decoders are reset so no overlap samples bleed into the new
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
        self.audio_disabled = false;
        if self.selected_audio_track == Some(id) {
            return Ok(());
        }
        self.decoders.reset_audio()?;
        self.selected_audio_track = Some(id);
        self.pending_output
            .retain(|output| !matches!(output, MediaOutput::Audio(_)));
        Ok(())
    }

    /// Disable audio decoding without disturbing video, chapters, or seek state.
    pub fn disable_audio(&mut self) {
        self.audio_disabled = true;
        self.selected_audio_track = None;
        self.pending_output
            .retain(|output| !matches!(output, MediaOutput::Audio(_)));
    }

    pub fn is_audio_disabled(&self) -> bool {
        self.audio_disabled
    }

    pub fn selected_subtitle_track(&self) -> Option<u32> {
        self.selected_subtitle_track
    }

    /// Select an embedded primary subtitle track (or `None` to disable subtitles).
    pub fn select_subtitle_track(&mut self, id: Option<u32>) -> Result<(), MediaError> {
        if let Some(track_id) = id {
            if !self
                .tracks
                .iter()
                .any(|t| t.id == track_id && matches!(t.kind, TrackKind::Subtitle))
            {
                return Err(MediaError::Unsupported(format!(
                    "no subtitle track {track_id}"
                )));
            }
        }
        self.selected_subtitle_track = id;
        Ok(())
    }

    /// Active secondary embedded subtitle track selection (for dual subtitles).
    pub fn selected_secondary_subtitle_track(&self) -> Option<u32> {
        self.selected_secondary_subtitle_track
    }

    /// Select a secondary embedded subtitle track (or `None` to disable).
    pub fn select_secondary_subtitle_track(&mut self, id: Option<u32>) -> Result<(), MediaError> {
        if let Some(track_id) = id {
            if !self
                .tracks
                .iter()
                .any(|t| t.id == track_id && matches!(t.kind, TrackKind::Subtitle))
            {
                return Err(MediaError::Unsupported(format!(
                    "no subtitle track {track_id}"
                )));
            }
        }
        self.selected_secondary_subtitle_track = id;
        Ok(())
    }

    /// Extract one embedded text subtitle track by ID without disturbing playback state.
    pub fn extract_subtitle_track(&self, id: u32) -> Result<SubtitleTrack, MediaError> {
        match &self.origin {
            MediaOrigin::LocalPath(path) => subtitle::extract_subtitle_track(path, id),
            MediaOrigin::ByteSource { source, hint } => {
                let mut tracks = subtitle::extract_subtitles_from_source(
                    Arc::clone(source),
                    hint.as_deref(),
                    Some(id),
                    false,
                )?;
                tracks
                    .pop()
                    .ok_or_else(|| MediaError::Unsupported(format!("no subtitle track {id}")))
            }
            MediaOrigin::Custom { .. } => Err(MediaError::Unsupported(
                "embedded subtitle extraction requires a local path or ByteSource".into(),
            )),
        }
    }

    /// Extract all embedded text subtitle tracks without disturbing playback state.
    pub fn extract_all_subtitles(&self) -> Result<Vec<SubtitleTrack>, MediaError> {
        match &self.origin {
            MediaOrigin::LocalPath(path) => subtitle::extract_subtitles(path),
            MediaOrigin::ByteSource { source, hint } => subtitle::extract_subtitles_from_source(
                Arc::clone(source),
                hint.as_deref(),
                None,
                false,
            ),
            MediaOrigin::Custom { .. } => Err(MediaError::Unsupported(
                "embedded subtitle extraction requires a local path or ByteSource".into(),
            )),
        }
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
            if is_ignored_audio(packet.track_id, &self.tracks, self.selected_audio_track)
                || is_ignored_video(packet.track_id, &self.tracks, self.selected_video_track)
            {
                continue;
            }
            let track_id = packet.track_id;
            let mut outputs = self.decoders.decode_symphonia_packet(&packet)?;
            for output in &mut outputs {
                set_track_id(output, track_id);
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
        // Perform the seek on an isolated candidate reader so a failed seek or
        // range error leaves `self` (its demuxer, decoders, and pending outputs)
        // completely untouched at the prior playback state.
        let mut candidate = MediaFile::open_origin(self.origin.clone())?;
        candidate.apply_track_selections_from(self);
        let outcome = candidate.seek_inner(position_seconds)?;
        *self = candidate;
        Ok(outcome)
    }

    fn apply_track_selections_from(&mut self, prev: &Self) {
        if prev.selected_video_track.is_some_and(|id| {
            self.tracks
                .iter()
                .any(|t| t.id == id && matches!(t.kind, TrackKind::Video))
        }) {
            self.selected_video_track = prev.selected_video_track;
        }
        self.audio_disabled = prev.audio_disabled;
        self.selected_audio_track = if prev.audio_disabled {
            None
        } else if prev
            .selected_audio_track
            .is_some_and(|id| self.decoders.has_audio(id))
        {
            prev.selected_audio_track
        } else {
            self.selected_audio_track
        };
        self.selected_subtitle_track = prev.selected_subtitle_track;
        self.selected_secondary_subtitle_track = prev.selected_secondary_subtitle_track;
    }

    fn reopen(&mut self) -> Result<(), MediaError> {
        let selected_video = self.selected_video_track;
        let selected_audio = self.selected_audio_track;
        let audio_disabled = self.audio_disabled;
        let selected_subtitle = self.selected_subtitle_track;
        let selected_secondary_subtitle = self.selected_secondary_subtitle_track;
        let fresh = MediaFile::open_origin(self.origin.clone())?;
        self.format = fresh.format;
        self.tracks = fresh.tracks;
        self.duration_seconds = fresh.duration_seconds;
        self.decoders = fresh.decoders;
        self.selected_video_track = if selected_video.is_some_and(|id| {
            self.tracks
                .iter()
                .any(|t| t.id == id && matches!(t.kind, TrackKind::Video))
        }) {
            selected_video
        } else {
            fresh.selected_video_track
        };
        // A fresh reader means fresh decoders; keep the user's choice instead
        // of silently reverting to the first track on every seek.
        self.audio_disabled = audio_disabled;
        self.selected_audio_track = if audio_disabled {
            None
        } else if selected_audio.is_some_and(|id| self.decoders.has_audio(id)) {
            selected_audio
        } else {
            fresh.selected_audio_track
        };
        self.selected_subtitle_track = selected_subtitle;
        self.selected_secondary_subtitle_track = selected_secondary_subtitle;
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

        let seek_track_hint = self.selected_video_track.or(self.selected_audio_track);

        // Accurate seek to the requested target, as required by the demuxer API.
        let target_seek = self
            .format
            .seek(
                SeekMode::Accurate,
                SeekTo::Time {
                    time,
                    track_id: seek_track_hint,
                },
            )
            .map_err(|e| MediaError::Seek(e.to_string()))?;

        // Symphonia readers (notably MKV) cannot seek backwards from the
        // current read position. Rebuild the reader so the preroll seek always
        // starts at the beginning of the stream.
        self.reopen()?;
        let preroll_window = if self.has_video() {
            SEEK_PREROLL_SECONDS
        } else {
            AUDIO_ONLY_PREROLL_SECONDS
        };
        let preroll = (position_seconds - preroll_window).max(0.0);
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
            if is_ignored_audio(p.track_id, tracks, self.selected_audio_track)
                || is_ignored_video(p.track_id, tracks, self.selected_video_track)
            {
                continue;
            }
            let track_id = p.track_id;
            let outputs = decoders.decode_symphonia_packet(&p)?;
            for mut output in outputs {
                set_track_id(&mut output, track_id);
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
            self.decoder_flushed = true;
            for mut output in decoders.flush() {
                let flushed_track = if output.track_id() != 0 {
                    output.track_id()
                } else {
                    seek_track_id
                };
                set_track_id(&mut output, flushed_track);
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

/// Packets of an unselected video track are skipped when multiple video tracks exist.
fn is_ignored_video(track_id: u32, tracks: &[Track], selected: Option<u32>) -> bool {
    selected.is_some()
        && tracks
            .iter()
            .any(|t| t.id == track_id && matches!(t.kind, TrackKind::Video))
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

fn video_codec_name(codec: symphonia::core::codecs::video::VideoCodecId) -> String {
    let known = [
        (video_ids::CODEC_ID_H264, "h264"),
        (video_ids::CODEC_ID_HEVC, "hevc"),
        (video_ids::CODEC_ID_VP8, "vp8"),
        (video_ids::CODEC_ID_VP9, "vp9"),
        (video_ids::CODEC_ID_AV1, "av1"),
        (video_ids::CODEC_ID_MPEG1, "mpeg1"),
        (video_ids::CODEC_ID_MPEG2, "mpeg2"),
        (video_ids::CODEC_ID_MPEG4, "mpeg4"),
        (video_ids::CODEC_ID_MJPEG, "mjpeg"),
        (video_ids::CODEC_ID_THEORA, "theora"),
        (video_ids::CODEC_ID_VC1, "vc1"),
        (video_ids::CODEC_ID_VVC, "vvc"),
    ];
    known
        .iter()
        .find_map(|(id, name)| (*id == codec).then(|| (*name).to_string()))
        .unwrap_or_else(|| format!("{codec:?}"))
}

fn audio_codec_name(codec: symphonia::core::codecs::audio::AudioCodecId) -> String {
    let known = [
        (audio_ids::CODEC_ID_AAC, "aac"),
        (audio_ids::CODEC_ID_FLAC, "flac"),
        (audio_ids::CODEC_ID_MP1, "mp1"),
        (audio_ids::CODEC_ID_MP2, "mp2"),
        (audio_ids::CODEC_ID_MP3, "mp3"),
        (audio_ids::CODEC_ID_VORBIS, "vorbis"),
        (audio_ids::CODEC_ID_OPUS, "opus"),
        (audio_ids::CODEC_ID_ALAC, "alac"),
        (audio_ids::CODEC_ID_AC3, "ac3"),
        (audio_ids::CODEC_ID_EAC3, "eac3"),
        (audio_ids::CODEC_ID_DCA, "dts"),
        (audio_ids::CODEC_ID_TRUEHD, "truehd"),
        (audio_ids::CODEC_ID_WAVPACK, "wavpack"),
        (audio_ids::CODEC_ID_MONKEYS_AUDIO, "ape"),
        (audio_ids::CODEC_ID_PCM_S8, "pcm_s8"),
        (audio_ids::CODEC_ID_PCM_S8_PLANAR, "pcm_s8"),
        (audio_ids::CODEC_ID_PCM_U8, "pcm_u8"),
        (audio_ids::CODEC_ID_PCM_U8_PLANAR, "pcm_u8"),
        (audio_ids::CODEC_ID_PCM_S16LE, "pcm_s16le"),
        (audio_ids::CODEC_ID_PCM_S16LE_PLANAR, "pcm_s16le"),
        (audio_ids::CODEC_ID_PCM_S16BE, "pcm_s16be"),
        (audio_ids::CODEC_ID_PCM_S16BE_PLANAR, "pcm_s16be"),
        (audio_ids::CODEC_ID_PCM_U16LE, "pcm_u16le"),
        (audio_ids::CODEC_ID_PCM_U16LE_PLANAR, "pcm_u16le"),
        (audio_ids::CODEC_ID_PCM_U16BE, "pcm_u16be"),
        (audio_ids::CODEC_ID_PCM_U16BE_PLANAR, "pcm_u16be"),
        (audio_ids::CODEC_ID_PCM_S24LE, "pcm_s24le"),
        (audio_ids::CODEC_ID_PCM_S24LE_PLANAR, "pcm_s24le"),
        (audio_ids::CODEC_ID_PCM_S24BE, "pcm_s24be"),
        (audio_ids::CODEC_ID_PCM_S24BE_PLANAR, "pcm_s24be"),
        (audio_ids::CODEC_ID_PCM_U24LE, "pcm_u24le"),
        (audio_ids::CODEC_ID_PCM_U24LE_PLANAR, "pcm_u24le"),
        (audio_ids::CODEC_ID_PCM_U24BE, "pcm_u24be"),
        (audio_ids::CODEC_ID_PCM_U24BE_PLANAR, "pcm_u24be"),
        (audio_ids::CODEC_ID_PCM_S32LE, "pcm_s32le"),
        (audio_ids::CODEC_ID_PCM_S32LE_PLANAR, "pcm_s32le"),
        (audio_ids::CODEC_ID_PCM_S32BE, "pcm_s32be"),
        (audio_ids::CODEC_ID_PCM_S32BE_PLANAR, "pcm_s32be"),
        (audio_ids::CODEC_ID_PCM_U32LE, "pcm_u32le"),
        (audio_ids::CODEC_ID_PCM_U32LE_PLANAR, "pcm_u32le"),
        (audio_ids::CODEC_ID_PCM_U32BE, "pcm_u32be"),
        (audio_ids::CODEC_ID_PCM_U32BE_PLANAR, "pcm_u32be"),
        (audio_ids::CODEC_ID_PCM_F32LE, "pcm_f32le"),
        (audio_ids::CODEC_ID_PCM_F32LE_PLANAR, "pcm_f32le"),
        (audio_ids::CODEC_ID_PCM_F32BE, "pcm_f32be"),
        (audio_ids::CODEC_ID_PCM_F32BE_PLANAR, "pcm_f32be"),
        (audio_ids::CODEC_ID_PCM_F64LE, "pcm_f64le"),
        (audio_ids::CODEC_ID_PCM_F64LE_PLANAR, "pcm_f64le"),
        (audio_ids::CODEC_ID_PCM_F64BE, "pcm_f64be"),
        (audio_ids::CODEC_ID_PCM_F64BE_PLANAR, "pcm_f64be"),
        (audio_ids::CODEC_ID_PCM_ALAW, "pcm_alaw"),
        (audio_ids::CODEC_ID_PCM_MULAW, "pcm_mulaw"),
        (audio_ids::CODEC_ID_ADPCM_MS, "adpcm_ms"),
        (audio_ids::CODEC_ID_ADPCM_IMA_WAV, "adpcm_ima_wav"),
        (audio_ids::CODEC_ID_ADPCM_IMA_QT, "adpcm_ima_qt"),
        (audio_ids::CODEC_ID_ADPCM_G722, "adpcm_g722"),
        (audio_ids::CODEC_ID_ADPCM_G726, "adpcm_g726"),
        (audio_ids::CODEC_ID_ADPCM_G726LE, "adpcm_g726"),
    ];
    known
        .iter()
        .find_map(|(id, name)| (*id == codec).then(|| (*name).to_string()))
        .unwrap_or_else(|| format!("{codec:?}"))
}

fn build_track(t: &symphonia::core::formats::Track, title: Option<String>) -> Track {
    let mut kind = TrackKind::Other;
    let mut codec = String::new();
    let mut width = None;
    let mut height = None;
    let mut sample_rate = None;
    let mut channels = None;
    let mut bits_per_sample = None;
    let mut extra_data = None;
    let mut audio_params = None;
    match &t.codec_params {
        Some(CodecParameters::Video(v)) => {
            kind = TrackKind::Video;
            codec = video_codec_name(v.codec);
            width = v.width;
            height = v.height;
            if let Some(ed) = v.extra_data.first() {
                extra_data = Some(ed.data.to_vec());
            }
        }
        Some(CodecParameters::Audio(a)) => {
            kind = TrackKind::Audio;
            codec = audio_codec_name(a.codec);
            sample_rate = a.sample_rate;
            channels = a.channels.as_ref().map(|c| c.count() as u16);
            bits_per_sample = a.bits_per_sample.or(a.bits_per_coded_sample);
            extra_data = a.extra_data.as_ref().map(|b| b.to_vec());
            audio_params = Some(a.clone());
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
    let time_base = t
        .time_base
        .map(|tb| (tb.numer.get(), tb.denom.get()))
        .or_else(|| sample_rate.filter(|&sr| sr > 0).map(|sr| (1, sr)));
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
        title,
        width,
        height,
        sample_rate,
        channels,
        bits_per_sample,
        time_base,
        extra_data,
        bitstream_format,
        is_default: t.flags.contains(TrackFlags::DEFAULT),
        is_forced: t.flags.contains(TrackFlags::FORCED),
        is_commentary: t.flags.contains(TrackFlags::COMMENTARY),
        is_hearing_impaired: t.flags.contains(TrackFlags::HEARING_IMPAIRED),
        audio_params,
    }
}

fn byte_source_has_mp4_magic(source: &dyn ByteSource) -> bool {
    let mut header = [0u8; 12];
    source
        .read_at(0, &mut header)
        .is_ok_and(|n| n >= 8 && &header[4..8] == b"ftyp")
}

/// Bounded EBML scanner over a [`ByteSource`] to read Matroska track titles
/// without buffering the whole stream.
fn mkv_track_titles_from_source(source: &dyn ByteSource) -> HashMap<u32, String> {
    let mut titles = HashMap::new();
    let mut magic = [0u8; 4];
    if !source
        .read_at(0, &mut magic)
        .is_ok_and(|n| n == 4 && magic == [0x1A, 0x45, 0xDF, 0xA3])
    {
        return titles;
    }
    const MAX_HEADER_SCAN: usize = 2 * 1024 * 1024;
    let max_bytes = source
        .len()
        .map(|len| usize::try_from(len.min(MAX_HEADER_SCAN as u64)).unwrap_or(MAX_HEADER_SCAN))
        .unwrap_or(256 * 1024);
    let mut buf = vec![0u8; max_bytes];
    let mut filled = 0usize;
    while filled < buf.len() {
        match source.read_at(filled as u64, &mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(_) => break,
        }
    }
    buf.truncate(filled);
    scan_ebml_for_tracks(&buf, &mut titles);
    titles
}

/// Bounded EBML scanner to read Matroska `TrackEntry -> (TrackNumber, Name)`
/// titles that Symphonia 0.6.1 does not expose on `Track`.
fn mkv_track_titles(path: &Path) -> HashMap<u32, String> {
    let mut titles = HashMap::new();
    let is_mkv = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "mkv" | "mka" | "mks" | "webm"
            )
        });
    if !is_mkv {
        return titles;
    }
    let Ok(mut file) = File::open(path) else {
        return titles;
    };
    // Read at most the first 2 MiB of header bytes; Matroska Tracks live near
    // the beginning of the Segment before the first Cluster.
    const MAX_HEADER_SCAN: u64 = 2 * 1024 * 1024;
    let Ok(file_len) = file.metadata().map(|m| m.len()) else {
        return titles;
    };
    let mut buf = Vec::new();
    if file.seek(SeekFrom::Start(0)).is_err() {
        return titles;
    }
    if file
        .take(file_len.min(MAX_HEADER_SCAN))
        .read_to_end(&mut buf)
        .is_err()
    {
        return titles;
    }
    scan_ebml_for_tracks(&buf, &mut titles);
    titles
}

fn scan_ebml_for_tracks(buf: &[u8], out: &mut HashMap<u32, String>) {
    // EBML header magic is 0x1A 0x45 0xDF 0xA3.
    if buf.len() < 4 || buf[..4] != [0x1A, 0x45, 0xDF, 0xA3] {
        return;
    }
    let mut pos = 0usize;
    while let Some((id, size, payload_start)) = read_ebml_element(buf, pos) {
        let payload_end = size
            .and_then(|s| payload_start.checked_add(s))
            .unwrap_or(buf.len())
            .min(buf.len());
        match id {
            // Segment (0x18538067): descend into children.
            0x1853_8067 => {
                scan_segment_children(&buf[payload_start..payload_end], out);
                return;
            }
            _ => {
                if payload_end <= pos {
                    break;
                }
                pos = payload_end;
            }
        }
    }
}

fn scan_segment_children(buf: &[u8], out: &mut HashMap<u32, String>) {
    let mut pos = 0usize;
    while let Some((id, size, payload_start)) = read_ebml_element(buf, pos) {
        let payload_end = size
            .and_then(|s| payload_start.checked_add(s))
            .unwrap_or(buf.len())
            .min(buf.len());
        match id {
            // Tracks (0x1654AE6B)
            0x1654_AE6B => {
                parse_tracks_element(&buf[payload_start..payload_end], out);
                return;
            }
            // Cluster (0x1F43B675): stop scanning media payload.
            0x1F43_B675 => return,
            _ => {
                if payload_end <= pos {
                    break;
                }
                pos = payload_end;
            }
        }
    }
}

fn parse_tracks_element(buf: &[u8], out: &mut HashMap<u32, String>) {
    let mut pos = 0usize;
    while let Some((id, size, payload_start)) = read_ebml_element(buf, pos) {
        let payload_end = size
            .and_then(|s| payload_start.checked_add(s))
            .unwrap_or(buf.len())
            .min(buf.len());
        if id == 0xAE {
            parse_track_entry(&buf[payload_start..payload_end], out);
        }
        if payload_end <= pos {
            break;
        }
        pos = payload_end;
    }
}

fn parse_track_entry(buf: &[u8], out: &mut HashMap<u32, String>) {
    let mut pos = 0usize;
    let mut track_num: Option<u32> = None;
    let mut name: Option<String> = None;
    while let Some((id, size, payload_start)) = read_ebml_element(buf, pos) {
        let payload_end = size
            .and_then(|s| payload_start.checked_add(s))
            .unwrap_or(buf.len())
            .min(buf.len());
        let payload = &buf[payload_start..payload_end];
        match id {
            // TrackNumber (0xD7)
            0xD7 if !payload.is_empty() && payload.len() <= 8 => {
                let mut value = 0u64;
                for &b in payload {
                    value = (value << 8) | u64::from(b);
                }
                track_num = u32::try_from(value).ok();
            }
            // Name (0x536E)
            0x536E => {
                let text = String::from_utf8_lossy(payload).trim().to_owned();
                if !text.is_empty() {
                    name = Some(text);
                }
            }
            _ => {}
        }
        if payload_end <= pos {
            break;
        }
        pos = payload_end;
    }
    if let (Some(id), Some(title)) = (track_num, name) {
        out.insert(id, title);
    }
}

fn read_ebml_element(buf: &[u8], pos: usize) -> Option<(u32, Option<usize>, usize)> {
    if pos >= buf.len() {
        return None;
    }
    let first = buf[pos];
    if first == 0 {
        return None;
    }
    let id_len = first.leading_zeros() as usize + 1;
    if id_len > 4 || pos + id_len > buf.len() {
        return None;
    }
    let mut id = 0u32;
    for &b in &buf[pos..pos + id_len] {
        id = (id << 8) | u32::from(b);
    }
    let size_pos = pos + id_len;
    if size_pos >= buf.len() {
        return None;
    }
    let size_first = buf[size_pos];
    if size_first == 0 {
        return None;
    }
    let size_len = size_first.leading_zeros() as usize + 1;
    if size_len > 8 || size_pos + size_len > buf.len() {
        return None;
    }
    let mask = if size_len >= 8 { 0 } else { 0xFFu8 >> size_len };
    let mut size = u64::from(size_first & mask);
    let mut all_ones = (size_first & mask) == mask;
    for &b in &buf[size_pos + 1..size_pos + size_len] {
        size = (size << 8) | u64::from(b);
        all_ones &= b == 0xFF;
    }
    let payload_start = size_pos + size_len;
    let resolved_size = if all_ones {
        None
    } else {
        usize::try_from(size).ok()
    };
    Some((id, resolved_size, payload_start))
}

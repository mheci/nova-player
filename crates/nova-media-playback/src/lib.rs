//! Bridge from `nova-media` decoded output to the `nova-playback` sources.
//!
//! One `MediaFile` is shared by an audio handle and a video handle. Either
//! handle pulls decoded output; video frames produced by an audio pull wait in
//! a bounded queue and vice versa. The `Feeder` still owns channel downmix and
//! resampling, so decoded multichannel audio is passed through unchanged.

#![forbid(unsafe_code)]

use nova_media::{
    AudioBlock, MediaError, MediaFile, MediaOutput, SeekOutcome, TrackKind,
    VideoFrame as MediaVideoFrame, VideoPicture,
};
use nova_playback::{
    AudioSource, PlaybackCore, PushOutcome, VideoFrame, VideoFrameError, VideoSource,
};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

/// Cumulative decoder/output counters for one `MediaSource`.
#[derive(Debug, Clone, Copy, Default)]
pub struct MediaStats {
    pub video_frames: u64,
    pub audio_blocks: u64,
    pub audio_frames: u64,
    pub first_video_pts: Option<f64>,
    pub last_video_pts: Option<f64>,
    pub first_audio_pts: Option<f64>,
    pub last_audio_pts: Option<f64>,
    /// Recoverable demux errors skipped by the pump.
    pub demux_errors: u64,
    /// Dropped frames reported by the last `MediaFile::seek`.
    pub last_seek: Option<SeekOutcome>,
    /// First video PTS in seconds after the last seek, as actually produced.
    pub first_video_pts_after_seek: Option<f64>,
}

struct Shared {
    media: MediaFile,
    video_track: Option<u32>,
    audio_track: Option<u32>,
    video_tick: f64,
    audio_tick: f64,
    channels: usize,
    sample_rate: u32,
    video_pending: VecDeque<VideoFrame>,
    audio_pending: VecDeque<AudioBlock>,
    audio_offset: usize,
    /// True while the most recent seek's first video frame has not been seen.
    awaiting_seek_video: bool,
    no_audio: bool,
    eof: bool,
    stats: MediaStats,
}

impl Shared {
    fn open(path: &str) -> Result<Self, MediaError> {
        let media = MediaFile::open(path)?;
        let video_track = media
            .tracks()
            .iter()
            .find(|t| matches!(t.kind, TrackKind::Video))
            .map(|t| t.id);
        let audio_track = media
            .tracks()
            .iter()
            .find(|t| matches!(t.kind, TrackKind::Audio))
            .map(|t| t.id);
        let tick = |id: u32| {
            media
                .tracks()
                .iter()
                .find(|t| t.id == id)
                .and_then(|t| t.time_base)
                .map_or(0.0, |(n, d)| if d == 0 { 0.0 } else { n as f64 / d as f64 })
        };
        let video_tick = video_track.map_or(0.0, tick);
        let audio_tick = audio_track.map_or(0.0, tick);
        let channels = audio_track
            .and_then(|id| {
                media
                    .tracks()
                    .iter()
                    .find(|t| t.id == id)
                    .and_then(|t| t.channels)
            })
            .unwrap_or(2)
            .max(1) as usize;
        let sample_rate = audio_track
            .and_then(|id| {
                media
                    .tracks()
                    .iter()
                    .find(|t| t.id == id)
                    .and_then(|t| t.sample_rate)
            })
            .unwrap_or(48_000)
            .max(1);
        Ok(Self {
            media,
            video_track,
            audio_track,
            video_tick,
            audio_tick,
            channels,
            sample_rate,
            video_pending: VecDeque::new(),
            audio_pending: VecDeque::new(),
            audio_offset: 0,
            awaiting_seek_video: false,
            no_audio: audio_track.is_none(),
            eof: false,
            stats: MediaStats::default(),
        })
    }

    /// Pull one decoded output, skipping recoverable container errors.
    fn pump(&mut self) -> Option<MediaOutput> {
        loop {
            match self.media.next_output() {
                Ok(Some(output)) => return Some(output),
                Ok(None) => {
                    self.eof = true;
                    return None;
                }
                Err(MediaError::ContainerFatal(_)) => {
                    self.eof = true;
                    return None;
                }
                Err(error) => {
                    self.stats.demux_errors += 1;
                    if self.stats.demux_errors > 64 {
                        self.eof = true;
                        return None;
                    }
                    // Keep the error visible to a caller that prints stats; a
                    // single malformed packet must not end the stream.
                    eprintln!("nova-media-playback: skipped demux error: {error}");
                }
            }
        }
    }

    fn route(&mut self, output: MediaOutput) {
        match output {
            MediaOutput::Video(frame) => {
                if self.video_track.is_some_and(|id| id != frame.track_id) {
                    return;
                }
                let pts = frame.pts as f64 * self.video_tick;
                self.stats.video_frames += 1;
                if self.stats.first_video_pts.is_none() {
                    self.stats.first_video_pts = Some(pts);
                }
                self.stats.last_video_pts = Some(pts);
                if self.awaiting_seek_video {
                    self.stats.first_video_pts_after_seek = Some(pts);
                    self.awaiting_seek_video = false;
                }
                match convert_video(&frame, pts) {
                    Ok(frame) => self.video_pending.push_back(frame),
                    Err(error) => eprintln!("nova-media-playback: dropped video frame: {error}"),
                }
            }
            MediaOutput::Audio(block) => {
                if self.audio_track.is_some_and(|id| id != block.track_id) {
                    return;
                }
                let pts = block.pts as f64 * self.audio_tick;
                self.stats.audio_blocks += 1;
                self.stats.audio_frames += block.frames as u64;
                if self.stats.first_audio_pts.is_none() {
                    self.stats.first_audio_pts = Some(pts);
                }
                self.stats.last_audio_pts = Some(pts);
                self.audio_pending.push_back(block);
            }
        }
    }

    fn seek(&mut self, position: f64) {
        self.video_pending.clear();
        self.audio_pending.clear();
        self.audio_offset = 0;
        self.eof = false;
        self.awaiting_seek_video = true;
        self.stats.first_video_pts_after_seek = None;
        match self.media.seek(position) {
            Ok(outcome) => {
                self.stats.last_seek = Some(outcome);
            }
            Err(error) => {
                eprintln!("nova-media-playback: seek failed: {error}");
                self.eof = true;
            }
        }
    }
}

/// Open a local file and split it into playback handles.
pub struct MediaSource {
    shared: Rc<RefCell<Shared>>,
}

impl MediaSource {
    pub fn open(path: &str) -> Result<Self, MediaError> {
        Ok(Self {
            shared: Rc::new(RefCell::new(Shared::open(path)?)),
        })
    }

    /// The `AudioSource` half. Its `seek` performs the real demux seek.
    pub fn audio(&self) -> MediaAudioSource {
        MediaAudioSource {
            shared: Rc::clone(&self.shared),
        }
    }

    /// The `VideoSource` half.
    pub fn video(&self) -> MediaVideoSource {
        MediaVideoSource {
            shared: Rc::clone(&self.shared),
        }
    }

    /// Explicit worker seek. Prefer driving it through `AudioSource::seek`
    /// (called by `PlaybackCore` on `CompleteSeek`) so both halves reset together.
    pub fn seek(&self, position: f64) {
        self.shared.borrow_mut().seek(position);
    }

    pub fn stats(&self) -> MediaStats {
        self.shared.borrow().stats
    }

    pub fn duration_seconds(&self) -> Option<f64> {
        self.shared.borrow().media.duration_seconds()
    }

    /// Seconds per PTS tick for the selected video/audio tracks.
    pub fn video_tick(&self) -> f64 {
        self.shared.borrow().video_tick
    }

    pub fn audio_tick(&self) -> f64 {
        self.shared.borrow().audio_tick
    }
}

/// Interleaved f32 audio from the first audio track. Channel count and rate
/// come from the container; the `Feeder` downmixes/resamples to the device.
pub struct MediaAudioSource {
    shared: Rc<RefCell<Shared>>,
}

impl AudioSource for MediaAudioSource {
    fn channels(&self) -> usize {
        self.shared.borrow().channels
    }

    fn sample_rate(&self) -> u32 {
        self.shared.borrow().sample_rate
    }

    fn produce(&mut self, out: &mut [f32]) -> usize {
        let mut shared = self.shared.borrow_mut();
        if shared.no_audio {
            return 0;
        }
        let channels = shared.channels;
        let capacity = out.len() / channels;
        let mut written = 0usize;
        while written < capacity {
            if !shared.audio_pending.is_empty() {
                let offset = shared.audio_offset;
                let block = &shared.audio_pending[0];
                let remaining = block.samples.len().saturating_sub(offset);
                if remaining == 0 {
                    shared.audio_pending.pop_front();
                    shared.audio_offset = 0;
                    continue;
                }
                let frames = (capacity - written).min(remaining / channels);
                if frames == 0 {
                    break;
                }
                let end = offset + frames * channels;
                out[written * channels..(written + frames) * channels]
                    .copy_from_slice(&block.samples[offset..end]);
                shared.audio_offset = end;
                written += frames;
                continue;
            }
            let Some(output) = shared.pump() else {
                break;
            };
            shared.route(output);
        }
        written
    }

    fn seek(&mut self, media_seconds: f64) {
        self.shared.borrow_mut().seek(media_seconds);
    }

    fn is_eof(&self) -> bool {
        let shared = self.shared.borrow();
        shared.no_audio || (shared.eof && shared.audio_pending.is_empty())
    }
}

/// Decoded video in display order, already in seconds. Frames carry no
/// generation themselves: stamp them with `PlaybackCore::video_generation()`
/// captured at decode start (see `MediaVideoSource::push_next`).
pub struct MediaVideoSource {
    shared: Rc<RefCell<Shared>>,
}

impl MediaVideoSource {
    /// Pump one frame and hand it to the core with the generation captured
    /// before decoding. Returns `None` at EOF or when a frame is unusable.
    pub fn push_next(&mut self, core: &mut PlaybackCore) -> Option<PushOutcome> {
        let generation = core.video_generation();
        let frame = self.next_frame().ok()??;
        Some(core.push_video_frame(frame, generation))
    }

    /// Push decoded frames no later than `max_pts`, leaving later frames in
    /// the queue. This keeps decoding paced by the audio-master clock instead
    /// of draining the file as fast as the CPU allows.
    pub fn push_until(&mut self, core: &mut PlaybackCore, max_pts: f64) -> usize {
        let mut pushed = 0usize;
        loop {
            if self
                .shared
                .borrow()
                .video_pending
                .front()
                .is_some_and(|frame| frame.pts > max_pts)
            {
                break;
            }
            let generation = core.video_generation();
            let Some(frame) = self.next_frame().ok().flatten() else {
                break;
            };
            if frame.pts > max_pts {
                self.shared.borrow_mut().video_pending.push_front(frame);
                break;
            }
            core.push_video_frame(frame, generation);
            pushed += 1;
        }
        pushed
    }
}

impl VideoSource for MediaVideoSource {
    fn next_frame(&mut self) -> Result<Option<VideoFrame>, VideoFrameError> {
        let mut shared = self.shared.borrow_mut();
        while shared.video_pending.is_empty() && !shared.eof {
            let Some(output) = shared.pump() else {
                break;
            };
            shared.route(output);
        }
        Ok(shared.video_pending.pop_front())
    }

    fn seek(&mut self, media_seconds: f64) {
        self.shared.borrow_mut().seek(media_seconds);
    }
}

/// Map a decoded picture to the playback core's owned 8-bit YUV420p frame.
fn convert_video(frame: &MediaVideoFrame, pts: f64) -> Result<VideoFrame, VideoFrameError> {
    let (width, height) = (frame.width, frame.height);
    match &frame.picture {
        VideoPicture::H264(yuv) => VideoFrame::new(
            width,
            height,
            width,
            pts,
            yuv.y.clone(),
            yuv.u.clone(),
            yuv.v.clone(),
        ),
        VideoPicture::Hevc(_) => convert_hevc(&frame.picture, width, height, pts),
    }
}

fn convert_hevc(
    decoded: &nova_media::VideoPicture,
    width: usize,
    height: usize,
    pts: f64,
) -> Result<VideoFrame, VideoFrameError> {
    // shortcut: only 4:2:0 (and monochrome) HEVC maps to nova-playback's
    // YUV420p frame; upgrade with the core when other chroma formats land.
    let nova_media::VideoPicture::Hevc(decoded) = decoded else {
        return Err(VideoFrameError::InvalidStride);
    };
    let picture = &decoded.picture;
    if picture.chroma_format_idc != 0 && picture.chroma_format_idc != 1 {
        return Err(VideoFrameError::InvalidStride);
    }
    let (cx, cy, cw, ch) = picture.crop;
    let (cw, ch) = if cw == 0 || ch == 0 {
        (width, height)
    } else {
        (cw, ch)
    };
    if cw == 0 || ch == 0 {
        return Err(VideoFrameError::ZeroDimension);
    }
    let plane = |index: usize| {
        (
            picture.planes[index].data.as_slice(),
            picture.planes[index].stride,
        )
    };
    let (data, stride) = plane(0);
    let luma = copy_plane(data, stride, cx, cy, cw, ch, picture.bit_depth_luma)?;
    let (ucw, uch) = (cw / 2, ch / 2);
    let (u, v) = if picture.chroma_format_idc == 0 {
        (vec![128; ucw * uch], vec![128; ucw * uch])
    } else {
        let bit_depth = picture.bit_depth_chroma;
        let (data, stride) = plane(1);
        let u = copy_plane(data, stride, cx / 2, cy / 2, ucw, uch, bit_depth)?;
        let (data, stride) = plane(2);
        let v = copy_plane(data, stride, cx / 2, cy / 2, ucw, uch, bit_depth)?;
        (u, v)
    };
    VideoFrame::new(cw, ch, cw, pts, luma, u, v)
}

fn copy_plane(
    data: &[u16],
    stride: usize,
    x: usize,
    y: usize,
    width: usize,
    height: usize,
    bit_depth: u8,
) -> Result<Vec<u8>, VideoFrameError> {
    if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(VideoFrameError::OddDimension);
    }
    let mut out = Vec::with_capacity(width * height);
    for row in y..y + height {
        for col in x..x + width {
            let sample = data.get(row * stride + col).copied().unwrap_or(0);
            out.push(narrow(sample, bit_depth));
        }
    }
    Ok(out)
}

fn narrow(sample: u16, bit_depth: u8) -> u8 {
    match bit_depth {
        0..=8 => (sample << (8usize.saturating_sub(bit_depth as usize))) as u8,
        _ => (sample >> (bit_depth - 8)) as u8,
    }
}

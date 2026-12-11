//! Pure-Rust streaming & growing-file media adapter for `nova-app-engine`.
//!
//! Bridges any [`nova_source::ByteSource`] (`HttpRangeSource`,
//! `BufferedByteSource`, `GrowingFileSource`, `HlsSegmentSource`) through
//! [`nova_media::MediaSession::open_arc_source`] into `nova-playback`'s
//! `AudioSource` and `PlaybackCore` video pipeline, with bounded queues,
//! immediate cancellation, and strict URL redaction.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

use nova_media::{
    parse_h264_sps_from_extra_data, parse_hevc_sps_from_extra_data, AudioBlock, MediaChapter,
    MediaError, MediaOutput, MediaSession, Track, VideoFrame as MediaVideoFrame, VideoPicture,
};
use nova_media_playback::{AbLoop, ClockMode, MediaOpenOptions, MediaStats};
use nova_playback::{
    AudioSource, PlaybackCore, VideoFrame as PlaybackVideoFrame, VideoFrameError, VideoSource,
};
use nova_source::redact::redact_url;
use nova_source::{
    BufferedByteSource, BufferedConfig, ByteSource, HlsConfig, HlsSegmentSource, HttpConfig,
    HttpRangeSource,
};

use crate::Error;

const MAX_AUDIO_PENDING_BLOCKS: usize = 256;
const MAX_AUDIO_PENDING_BYTES: usize = 8 * 1024 * 1024;
const MAX_VIDEO_PENDING_FRAMES: usize = 16;
const MAX_VIDEO_PENDING_BYTES: usize = 64 * 1024 * 1024;
const MAX_CONFIG_PROBE_OUTPUTS: usize = 64;
const MAX_DEMUX_ERRORS: u64 = 64;

/// Open a remote HTTP/HTTPS or HLS (`.m3u8`) URL as a bounded-memory
/// [`BufferedByteSource`], returning `(source, container_extension_hint)`.
///
/// Never embeds raw URLs, query parameters, or credentials in error text.
pub(crate) fn open_url_byte_source(
    url: &str,
    http: HttpConfig,
    hls: HlsConfig,
    buffered: BufferedConfig,
) -> Result<(Arc<dyn ByteSource>, Option<String>), Error> {
    let label = redact_url(url);
    let ext = url_extension_hint(url);
    let is_hls = ext.as_deref().is_some_and(|e| e == "m3u8");
    let raw: Arc<dyn ByteSource> = if is_hls {
        let mut hls_cfg = hls;
        hls_cfg.http = http;
        Arc::new(
            HlsSegmentSource::open_with_config(url, hls_cfg)
                .map_err(|e| Error::new(format!("HLS source {label}: {e}")))?,
        )
    } else {
        Arc::new(
            HttpRangeSource::open_with_config(url, http)
                .map_err(|e| Error::new(format!("HTTP source {label}: {e}")))?,
        )
    };
    let buffered_source: Arc<dyn ByteSource> = Arc::new(BufferedByteSource::new(raw, buffered));
    let container_hint = if is_hls { None } else { ext };
    Ok((buffered_source, container_hint))
}

/// Extract a lowercase container extension from a URL path without inspecting
/// query strings or fragments.
pub(crate) fn url_extension_hint(url: &str) -> Option<String> {
    let without_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
    let path_only = without_scheme.split(['?', '#']).next().unwrap_or_default();
    let (_, path_tail) = path_only.split_once('/')?;
    let segment = path_tail.rsplit('/').next()?;
    let (_, ext) = segment.rsplit_once('.')?;
    let clean = ext.trim().to_ascii_lowercase();
    (!clean.is_empty() && clean.len() <= 8 && clean.bytes().all(|b| b.is_ascii_alphanumeric()))
        .then_some(clean)
}

struct StreamShared {
    session: MediaSession,
    byte_source: Arc<dyn ByteSource>,
    video_track: Option<u32>,
    audio_track: Option<u32>,
    preferred_audio_track: Option<u32>,
    video_tick: f64,
    audio_tick: f64,
    declared_channels: Option<u16>,
    declared_rate: Option<u32>,
    channels: usize,
    sample_rate: u32,
    video_pending: VecDeque<PlaybackVideoFrame>,
    audio_pending: VecDeque<AudioBlock>,
    video_pending_bytes: usize,
    audio_pending_bytes: usize,
    audio_offset: usize,
    no_audio: bool,
    audio_enabled: bool,
    video_enabled: bool,
    silent_cursor_frames: u64,
    ab_loop: Option<AbLoop>,
    eof: bool,
    stats: MediaStats,
}

impl StreamShared {
    fn open(
        byte_source: Arc<dyn ByteSource>,
        hint: Option<&str>,
        options: MediaOpenOptions,
    ) -> Result<Self, MediaError> {
        let mut session = MediaSession::open_arc_source(Arc::clone(&byte_source), hint)?;
        let video_track = if options.video_enabled {
            session.selected_video_track()
        } else {
            None
        };
        let preferred_audio_track = session.selected_audio_track();
        let no_audio = preferred_audio_track.is_none();
        if !options.audio_enabled {
            session.disable_audio();
        }
        let audio_track = session.selected_audio_track();
        let video_tick = video_track.map_or(0.0, |id| track_tick(&session, id));
        let audio_tick = audio_track.map_or(0.0, |id| track_tick(&session, id));
        let declared_channels = audio_track.and_then(|id| {
            session
                .tracks()
                .iter()
                .find(|t| t.id == id)
                .and_then(|t| t.channels)
        });
        let declared_rate = audio_track.and_then(|id| {
            session
                .tracks()
                .iter()
                .find(|t| t.id == id)
                .and_then(|t| t.sample_rate)
        });
        let channels = declared_channels.unwrap_or(2).max(1) as usize;
        let sample_rate = declared_rate.unwrap_or(48_000).max(1);
        let mut shared = Self {
            session,
            byte_source,
            video_track,
            audio_track,
            preferred_audio_track,
            video_tick,
            audio_tick,
            declared_channels,
            declared_rate,
            channels,
            sample_rate,
            video_pending: VecDeque::new(),
            audio_pending: VecDeque::new(),
            video_pending_bytes: 0,
            audio_pending_bytes: 0,
            audio_offset: 0,
            no_audio,
            audio_enabled: options.audio_enabled,
            video_enabled: options.video_enabled,
            silent_cursor_frames: 0,
            ab_loop: None,
            eof: false,
            stats: MediaStats::default(),
        };
        shared.probe_audio_config();
        Ok(shared)
    }

    fn uses_silent_clock(&self) -> bool {
        (self.no_audio || !self.audio_enabled)
            && (self.video_track.is_some()
                || (!self.audio_enabled && self.session.duration_seconds().is_some()))
    }

    fn clock_mode(&self) -> ClockMode {
        if self.audio_enabled && !self.no_audio && self.audio_track.is_some() {
            ClockMode::AudioMaster
        } else {
            ClockMode::MonotonicWall
        }
    }

    fn silent_total_frames(&self) -> Option<u64> {
        let duration = self.session.duration_seconds()?;
        if !duration.is_finite() || duration <= 0.0 {
            return None;
        }
        Some((duration * f64::from(self.sample_rate)).ceil() as u64)
    }

    fn is_silent_eof(&self) -> bool {
        match self.silent_total_frames() {
            Some(total) => self.silent_cursor_frames >= total,
            None => self.eof && self.video_pending.is_empty(),
        }
    }

    fn probe_audio_config(&mut self) {
        let Some(track) = self.audio_track else {
            return;
        };
        for _ in 0..MAX_CONFIG_PROBE_OUTPUTS {
            match self.pump() {
                Some(MediaOutput::Audio(block)) if block.track_id == track => {
                    self.channels = block.channels.max(1) as usize;
                    if self.declared_rate.is_none() && block.sample_rate > 0 {
                        self.sample_rate = block.sample_rate;
                    }
                    self.route(MediaOutput::Audio(block));
                    return;
                }
                Some(output) => self.route(output),
                None => break,
            }
        }
    }

    fn select_audio_track(&mut self, id: u32) -> Result<(), MediaError> {
        self.session.select_audio_track(id)?;
        self.audio_track = Some(id);
        self.preferred_audio_track = Some(id);
        self.audio_enabled = true;
        self.audio_tick = track_tick(&self.session, id);
        let track = self.session.tracks().iter().find(|t| t.id == id);
        self.declared_channels = track.and_then(|t| t.channels);
        self.declared_rate = track.and_then(|t| t.sample_rate);
        self.channels = self.declared_channels.unwrap_or(2).max(1) as usize;
        self.sample_rate = self.declared_rate.unwrap_or(48_000).max(1);
        self.audio_pending.clear();
        self.audio_pending_bytes = 0;
        self.audio_offset = 0;
        self.no_audio = false;
        self.probe_audio_config();
        Ok(())
    }

    fn set_audio_enabled(&mut self, enabled: bool) -> Result<(), MediaError> {
        if !enabled {
            self.preferred_audio_track = self.audio_track.or(self.preferred_audio_track);
            self.session.disable_audio();
            self.audio_track = None;
            self.audio_enabled = false;
            self.audio_pending.clear();
            self.audio_pending_bytes = 0;
            self.audio_offset = 0;
            if let Some(pos) = self.stats.last_audio_pts.or(self.stats.last_video_pts) {
                if pos.is_finite() && pos >= 0.0 {
                    self.silent_cursor_frames = (pos * f64::from(self.sample_rate)).round() as u64;
                }
            }
            return Ok(());
        }
        if self.audio_enabled && self.audio_track.is_some() {
            return Ok(());
        }
        let target = self
            .preferred_audio_track
            .or_else(|| self.session.decodable_audio_tracks().first().map(|t| t.id));
        if let Some(id) = target {
            self.select_audio_track(id)?;
        } else {
            self.audio_enabled = true;
            self.no_audio = true;
        }
        Ok(())
    }

    fn pump(&mut self) -> Option<MediaOutput> {
        loop {
            match self.session.next_output() {
                Ok(Some(output)) => return Some(output),
                Ok(None) => {
                    self.eof = true;
                    return None;
                }
                Err(MediaError::ContainerFatal(_)) => {
                    self.stats.fatal_errors += 1;
                    self.stats.demux_errors += 1;
                    self.eof = true;
                    return None;
                }
                Err(_) => {
                    self.stats.demux_errors += 1;
                    if self.stats.demux_errors > MAX_DEMUX_ERRORS {
                        self.eof = true;
                        return None;
                    }
                }
            }
        }
    }

    fn route(&mut self, output: MediaOutput) {
        match output {
            MediaOutput::Video(frame) => {
                if !self.video_enabled || self.video_track.is_some_and(|id| id != frame.track_id) {
                    return;
                }
                let pts = frame.pts as f64 * self.video_tick;
                self.stats.video_frames += 1;
                if self.stats.first_video_pts.is_none() {
                    self.stats.first_video_pts = Some(pts);
                }
                self.stats.last_video_pts = Some(pts);
                match convert_video(&frame, pts) {
                    Ok(frame) => {
                        let bytes = frame.byte_len();
                        if self.video_pending.len() >= MAX_VIDEO_PENDING_FRAMES
                            || self.video_pending_bytes.saturating_add(bytes)
                                > MAX_VIDEO_PENDING_BYTES
                        {
                            self.stats.queue_full += 1;
                            self.stats.dropped_video_frames += 1;
                            return;
                        }
                        self.video_pending_bytes += bytes;
                        self.video_pending.push_back(frame);
                    }
                    Err(_) => {
                        self.stats.dropped_video_frames += 1;
                    }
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
                let bytes = block
                    .samples
                    .len()
                    .saturating_mul(std::mem::size_of::<f32>());
                if self.audio_pending.len() >= MAX_AUDIO_PENDING_BLOCKS
                    || self.audio_pending_bytes.saturating_add(bytes) > MAX_AUDIO_PENDING_BYTES
                {
                    self.stats.queue_full += 1;
                    self.stats.dropped_audio_blocks += 1;
                    return;
                }
                self.audio_pending_bytes += bytes;
                self.audio_pending.push_back(block);
            }
        }
    }

    fn seek(&mut self, position: f64) {
        self.video_pending.clear();
        self.audio_pending.clear();
        self.video_pending_bytes = 0;
        self.audio_pending_bytes = 0;
        self.audio_offset = 0;
        self.silent_cursor_frames = if position.is_finite() && position >= 0.0 {
            (position * f64::from(self.sample_rate)).round() as u64
        } else {
            0
        };
        self.eof = false;
        match self.session.seek(position) {
            Ok(outcome) => {
                self.stats.last_seek = Some(outcome);
            }
            Err(_) => {
                self.stats.seek_errors += 1;
                self.eof = true;
            }
        }
    }
}

fn lock(shared: &Arc<Mutex<StreamShared>>) -> MutexGuard<'_, StreamShared> {
    shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn track_tick(session: &MediaSession, id: u32) -> f64 {
    session
        .tracks()
        .iter()
        .find(|t| t.id == id)
        .and_then(|t| t.time_base)
        .map_or(0.0, |(n, d)| if d == 0 { 0.0 } else { n as f64 / d as f64 })
}

/// Shared pure-Rust streaming media owner backed by [`nova_source::ByteSource`].
pub(crate) struct StreamMedia {
    shared: Arc<Mutex<StreamShared>>,
}

impl StreamMedia {
    pub(crate) fn open(
        byte_source: Arc<dyn ByteSource>,
        hint: Option<&str>,
        options: MediaOpenOptions,
    ) -> Result<Self, MediaError> {
        Ok(Self {
            shared: Arc::new(Mutex::new(StreamShared::open(byte_source, hint, options)?)),
        })
    }

    pub(crate) fn audio(&self) -> StreamAudioSource {
        StreamAudioSource {
            shared: Arc::clone(&self.shared),
            speed: 1.0,
        }
    }

    pub(crate) fn video(&self) -> StreamVideoSource {
        StreamVideoSource {
            shared: Arc::clone(&self.shared),
        }
    }

    pub(crate) fn cancel(&self) {
        lock(&self.shared).byte_source.cancel();
    }

    pub(crate) fn tracks(&self) -> Vec<Track> {
        lock(&self.shared).session.tracks().to_vec()
    }

    pub(crate) fn chapters(&self) -> Vec<MediaChapter> {
        lock(&self.shared).session.chapters().to_vec()
    }

    pub(crate) fn duration_seconds(&self) -> Option<f64> {
        lock(&self.shared).session.duration_seconds()
    }

    pub(crate) fn is_video_only(&self) -> bool {
        lock(&self.shared).session.is_video_only()
    }

    pub(crate) fn is_audio_only(&self) -> bool {
        lock(&self.shared).session.is_audio_only()
    }

    pub(crate) fn clock_mode(&self) -> ClockMode {
        lock(&self.shared).clock_mode()
    }

    pub(crate) fn selected_audio_track(&self) -> Option<u32> {
        lock(&self.shared).audio_track
    }

    pub(crate) fn select_audio_track(&self, id: u32) -> Result<(), MediaError> {
        lock(&self.shared).select_audio_track(id)
    }

    pub(crate) fn set_audio_enabled(&self, enabled: bool) -> Result<(), MediaError> {
        lock(&self.shared).set_audio_enabled(enabled)
    }

    pub(crate) fn selected_subtitle_track(&self) -> Option<u32> {
        lock(&self.shared).session.selected_subtitle_track()
    }

    pub(crate) fn select_subtitle_track(&self, id: Option<u32>) -> Result<(), MediaError> {
        lock(&self.shared).session.select_subtitle_track(id)
    }

    pub(crate) fn selected_secondary_subtitle_track(&self) -> Option<u32> {
        lock(&self.shared)
            .session
            .selected_secondary_subtitle_track()
    }

    pub(crate) fn select_secondary_subtitle_track(
        &self,
        id: Option<u32>,
    ) -> Result<(), MediaError> {
        lock(&self.shared)
            .session
            .select_secondary_subtitle_track(id)
    }

    pub(crate) fn set_ab_loop(&self, start: f64, end: f64) -> Result<AbLoop, Error> {
        let ab = AbLoop::new(start, end).map_err(|e| Error::new(e.to_string()))?;
        let mut shared = lock(&self.shared);
        if let Some(duration) = shared.session.duration_seconds() {
            if duration.is_finite() && start >= duration {
                return Err(Error::new(format!(
                    "A-B loop start {start} exceeds duration {duration}"
                )));
            }
        }
        shared.ab_loop = Some(ab);
        Ok(ab)
    }

    pub(crate) fn clear_ab_loop(&self) {
        lock(&self.shared).ab_loop = None;
    }

    pub(crate) fn check_ab_loop(&self, position: f64) -> Option<f64> {
        lock(&self.shared)
            .ab_loop
            .filter(|ab| ab.should_wrap(position))
            .map(|ab| ab.start)
    }

    pub(crate) fn stats(&self) -> MediaStats {
        lock(&self.shared).stats
    }

    pub(crate) fn video_fps(&self) -> Option<f64> {
        let shared = lock(&self.shared);
        let track_id = shared.video_track?;
        let track = shared.session.tracks().iter().find(|t| t.id == track_id)?;
        let extra = track.extra_data.as_deref()?;
        match track.codec.as_str() {
            "h264" => parse_h264_sps_from_extra_data(extra).and_then(|s| s.fps),
            "hevc" => parse_hevc_sps_from_extra_data(extra).and_then(|s| s.fps),
            _ => None,
        }
    }
}

pub(crate) struct StreamAudioSource {
    shared: Arc<Mutex<StreamShared>>,
    speed: f64,
}

impl AudioSource for StreamAudioSource {
    fn channels(&self) -> usize {
        lock(&self.shared).channels
    }

    fn sample_rate(&self) -> u32 {
        lock(&self.shared).sample_rate
    }

    fn produce(&mut self, out: &mut [f32]) -> usize {
        let mut shared = lock(&self.shared);
        let channels = shared.channels.max(1);
        let capacity = out.len() / channels;
        if capacity == 0 {
            return 0;
        }
        if shared.uses_silent_clock() {
            let frames = match shared.silent_total_frames() {
                Some(total) => {
                    let remaining = total.saturating_sub(shared.silent_cursor_frames);
                    capacity.min(remaining as usize)
                }
                None => {
                    if shared.eof && shared.video_pending.is_empty() {
                        0
                    } else {
                        capacity
                    }
                }
            };
            if frames > 0 {
                out[..frames * channels].fill(0.0);
                shared.silent_cursor_frames =
                    shared.silent_cursor_frames.saturating_add(frames as u64);
            }
            return frames;
        }
        if shared.no_audio {
            return 0;
        }
        let mut written = 0usize;
        while written < capacity {
            if !shared.audio_pending.is_empty() {
                let offset = shared.audio_offset;
                let block = &shared.audio_pending[0];
                let remaining = block.samples.len().saturating_sub(offset);
                if remaining == 0 {
                    shared.audio_pending_bytes = shared
                        .audio_pending_bytes
                        .saturating_sub(block.samples.len() * std::mem::size_of::<f32>());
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

    fn set_speed(&mut self, speed: f64) {
        if speed.is_finite() && speed > 0.0 {
            self.speed = speed;
        }
    }

    fn seek(&mut self, media_seconds: f64) {
        lock(&self.shared).seek(media_seconds);
    }

    fn is_eof(&self) -> bool {
        let shared = lock(&self.shared);
        if shared.uses_silent_clock() {
            shared.is_silent_eof()
        } else {
            shared.no_audio || (shared.eof && shared.audio_pending.is_empty())
        }
    }

    fn speed(&self) -> f64 {
        self.speed
    }
}

pub(crate) struct StreamVideoSource {
    shared: Arc<Mutex<StreamShared>>,
}

impl StreamVideoSource {
    pub(crate) fn push_until(&mut self, core: &mut PlaybackCore, max_pts: f64) -> usize {
        let mut pushed = 0usize;
        loop {
            if lock(&self.shared)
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
                let mut shared = lock(&self.shared);
                shared.video_pending_bytes += frame.byte_len();
                shared.video_pending.push_front(frame);
                break;
            }
            core.push_video_frame(frame, generation);
            pushed += 1;
        }
        pushed
    }

    pub(crate) fn step_frame_forward(&mut self) -> Result<Option<PlaybackVideoFrame>, Error> {
        if lock(&self.shared).video_track.is_none() {
            return Ok(None);
        }
        let mut shared = lock(&self.shared);
        while shared.video_pending.is_empty() && !shared.eof {
            let Some(output) = shared.pump() else {
                break;
            };
            shared.route(output);
        }
        if let Some(frame) = shared.video_pending.pop_front() {
            shared.video_pending_bytes =
                shared.video_pending_bytes.saturating_sub(frame.byte_len());
            Ok(Some(frame))
        } else {
            Ok(None)
        }
    }
}

impl VideoSource for StreamVideoSource {
    fn next_frame(&mut self) -> Result<Option<PlaybackVideoFrame>, VideoFrameError> {
        Ok(self.step_frame_forward().ok().flatten())
    }

    fn seek(&mut self, media_seconds: f64) {
        lock(&self.shared).seek(media_seconds);
    }
}

fn convert_video(frame: &MediaVideoFrame, pts: f64) -> Result<PlaybackVideoFrame, Error> {
    let (width, height) = (frame.width, frame.height);
    match &frame.picture {
        VideoPicture::H264(yuv) => PlaybackVideoFrame::new(
            width,
            height,
            width,
            pts,
            yuv.y.clone(),
            yuv.u.clone(),
            yuv.v.clone(),
        )
        .map_err(|e| Error::new(e.to_string())),
        VideoPicture::Hevc(decoded) => {
            let picture = &decoded.picture;
            if !matches!(picture.chroma_format_idc, 0 | 1) {
                return Err(Error::new("unsupported HEVC chroma format"));
            }
            let (cx, cy, cw, ch) = picture.crop;
            let (cw, ch) = if cw == 0 || ch == 0 {
                (width, height)
            } else {
                (cw, ch)
            };
            if cw == 0 || ch == 0 || !cw.is_multiple_of(2) || !ch.is_multiple_of(2) {
                return Err(Error::new("invalid HEVC dimensions"));
            }
            let luma = copy_plane(
                &picture.planes[0].data,
                picture.planes[0].stride,
                cx,
                cy,
                cw,
                ch,
                picture.bit_depth_luma,
            );
            let (ucw, uch) = (cw / 2, ch / 2);
            let (u, v) = if picture.chroma_format_idc == 0 {
                (vec![128; ucw * uch], vec![128; ucw * uch])
            } else {
                let u = copy_plane(
                    &picture.planes[1].data,
                    picture.planes[1].stride,
                    cx / 2,
                    cy / 2,
                    ucw,
                    uch,
                    picture.bit_depth_chroma,
                );
                let v = copy_plane(
                    &picture.planes[2].data,
                    picture.planes[2].stride,
                    cx / 2,
                    cy / 2,
                    ucw,
                    uch,
                    picture.bit_depth_chroma,
                );
                (u, v)
            };
            PlaybackVideoFrame::new(cw, ch, cw, pts, luma, u, v)
                .map_err(|e| Error::new(e.to_string()))
        }
    }
}

fn copy_plane(
    data: &[u16],
    stride: usize,
    x: usize,
    y: usize,
    width: usize,
    height: usize,
    bit_depth: u8,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(width * height);
    for row in y..y + height {
        for col in x..x + width {
            let sample = data.get(row * stride + col).copied().unwrap_or(0);
            let narrowed = match bit_depth {
                0..=8 => (sample << 8usize.saturating_sub(usize::from(bit_depth))) as u8,
                _ => (sample >> (bit_depth - 8)) as u8,
            };
            out.push(narrowed);
        }
    }
    out
}

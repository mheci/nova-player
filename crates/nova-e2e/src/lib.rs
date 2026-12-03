#![forbid(unsafe_code)]
//! Headless end-to-end playback probe.
//!
//! Opens a local file through [`nova_media_playback`], drives
//! [`nova_playback`] on its headless audio path, and converts every selected
//! frame to RGBA with the surface-free [`nova_render::offscreen`] path. No
//! window, surface, audio device or display setting is touched.

use nova_media_playback::{MediaSource, MediaStats, MediaVideoSource};
use nova_playback::{
    AudioSource, PlaybackCommand, PlaybackCore, PlaybackEvent, PresentAction, VideoCounters,
    VideoFrame,
};
use nova_render::gpu::RenderError;
use nova_render::offscreen::{ColorSpace, OffscreenRenderer};
use std::fmt;
use std::time::{Duration, Instant};

/// Default renderer refresh period handed to the playback core.
pub const REFRESH_HZ: f64 = 240.0;
/// Playback window after each seek.
pub const POST_SEEK_SECONDS: f64 = 1.0;
/// Audio pump slice cap. The feeder produces whole 512-frame chunks
/// (~10.7 ms at 48 kHz), so finer slicing only pushes the clock ahead.
const AUDIO_SLICE: Duration = Duration::from_millis(50);
/// Admission lead for decoded video, matching the playback probe.
const VIDEO_LEAD: f64 = 0.05;
/// One frame at 24 fps, with a little room for demux/decoder ordering.
const SEEK_TOLERANCE: f64 = 0.1;

#[derive(Debug, Clone)]
pub struct ProbeOptions {
    pub seconds: f64,
    pub refresh_hz: f64,
    pub seeks: Vec<f64>,
}

impl Default for ProbeOptions {
    fn default() -> Self {
        Self {
            seconds: 3.0,
            refresh_hz: REFRESH_HZ,
            seeks: Vec::new(),
        }
    }
}

#[derive(Debug)]
pub enum ProbeError {
    InvalidOption(String),
    Open(String),
    Adapter(String),
    Playback(String),
    Render(RenderError),
}

impl fmt::Display for ProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidOption(message) => write!(f, "invalid option: {message}"),
            Self::Open(message) => write!(f, "open failed: {message}"),
            Self::Adapter(message) => write!(f, "media adapter failed: {message}"),
            Self::Playback(message) => write!(f, "playback setup failed: {message}"),
            Self::Render(error) => write!(f, "offscreen render failed: {error}"),
        }
    }
}

impl std::error::Error for ProbeError {}

/// One decoded frame converted to tightly packed RGBA8.
#[derive(Debug, Clone)]
pub struct RenderedFrame {
    pub pts: f64,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// What one seek landed on and what the following playback window did.
#[derive(Debug, Clone, PartialEq)]
pub struct SeekReport {
    pub target: f64,
    pub actual: f64,
    pub exact: bool,
    pub first_video_pts: Option<f64>,
    pub first_audio_pts: Option<f64>,
    pub preroll_frames: usize,
    pub generation_before: u64,
    pub generation_after: u64,
    pub queue_cleared: bool,
    pub pre_seek_frames: u64,
    pub selected: u64,
    pub rendered: u64,
    pub late: u64,
    pub superseded: u64,
    pub post_wall: f64,
    pub p50_ms: f64,
    pub p99_ms: f64,
}

/// What one run decoded, selected, rendered and failed on.
#[derive(Debug, Clone)]
pub struct ProbeReport {
    pub media_time: f64,
    pub loop_wall: f64,
    pub drift_ms: f64,
    pub video_frames: u64,
    pub audio_blocks: u64,
    pub audio_frames: u64,
    pub selected_frames: u64,
    pub rendered_frames: u64,
    pub present: u64,
    pub wait: u64,
    pub decision_drops: u64,
    pub p50_ms: f64,
    pub p99_ms: f64,
    pub width: u32,
    pub height: u32,
    pub rgba_len: usize,
    pub errors: usize,
    pub eof: bool,
    pub video: VideoCounters,
    pub queued: usize,
    pub queued_bytes: usize,
    pub media: MediaStats,
    pub last_error: Option<String>,
    pub seeks: Vec<SeekReport>,
}

/// Decode and render the first video frame of a file, for fixture checks.
pub fn first_frame_rgba(path: &str) -> Result<RenderedFrame, ProbeError> {
    let media = MediaSource::open(path).map_err(|error| ProbeError::Open(error.to_string()))?;
    let mut video = media.video();
    let frame = video
        .next_frame_checked()
        .map_err(|error| ProbeError::Adapter(error.to_string()))?
        .ok_or_else(|| ProbeError::Adapter("file has no video frame".into()))?;
    let renderer = OffscreenRenderer::new().map_err(ProbeError::Render)?;
    let rgba = renderer
        .render_yuv(
            frame.width as u32,
            frame.height as u32,
            &frame.y,
            &frame.u,
            &frame.v,
            frame.stride,
            frame.width / 2,
            ColorSpace::Bt709Limited,
        )
        .map_err(ProbeError::Render)?;
    Ok(RenderedFrame {
        pts: frame.pts,
        width: frame.width as u32,
        height: frame.height as u32,
        rgba,
    })
}

/// Play one file for up to `options.seconds`, then apply each seek and play a
/// short post-seek window. Every selected frame is presented and rendered.
pub fn run_probe(path: &str, options: &ProbeOptions) -> Result<ProbeReport, ProbeError> {
    if !options.seconds.is_finite() || options.seconds < 0.0 {
        return Err(ProbeError::InvalidOption(format!(
            "seconds must be finite and non-negative, got {}",
            options.seconds
        )));
    }
    if !options.refresh_hz.is_finite() || options.refresh_hz <= 0.0 {
        return Err(ProbeError::InvalidOption(format!(
            "refresh must be finite and positive, got {}",
            options.refresh_hz
        )));
    }
    for target in &options.seeks {
        if !target.is_finite() || *target < 0.0 {
            return Err(ProbeError::InvalidOption(format!(
                "seek target must be finite and non-negative, got {target}"
            )));
        }
    }

    let media = MediaSource::open(path).map_err(|error| ProbeError::Open(error.to_string()))?;
    let mut core = PlaybackCore::headless(
        Box::new(media.audio()) as Box<dyn AudioSource>,
        Duration::from_secs_f64(1.0 / options.refresh_hz),
    )
    .map_err(|error| ProbeError::Playback(error.to_string()))?;
    let video = media.video();
    let renderer = OffscreenRenderer::new().map_err(ProbeError::Render)?;
    let mut probe = Probe {
        media,
        core: &mut core,
        video,
        renderer,
        refresh_hz: options.refresh_hz,
        selected: 0,
        rendered: 0,
        present: 0,
        wait: 0,
        decision_drops: 0,
        width: 0,
        height: 0,
        rgba_len: 0,
        run_errors: 0,
        eof: false,
    };

    let initial = probe.play_for(options.seconds)?;
    let mut seeks = Vec::with_capacity(options.seeks.len());
    for target in &options.seeks {
        let mut report = probe.seek(*target)?;
        let post = probe.play_for(POST_SEEK_SECONDS)?;
        report.selected = post.selected;
        report.rendered = post.rendered;
        report.late = post.late;
        report.superseded = post.superseded;
        report.post_wall = post.wall;
        report.p50_ms = post.p50_ms;
        report.p99_ms = post.p99_ms;
        seeks.push(report);
    }

    let media = probe.media.stats();
    let last_error = probe.media.last_error().map(|error| error.to_string());
    let video = probe.core.video_counters();
    let mut errors = probe.run_errors;
    errors = errors.saturating_add(
        (media.demux_errors
            + media.fatal_errors
            + media.seek_errors
            + media.queue_full
            + media.dropped_video_frames
            + media.dropped_audio_blocks) as usize,
    );
    errors = errors.saturating_add(video.rejected as usize);
    if video.selected != probe.selected {
        errors = errors.saturating_add(1);
    }
    if probe.rendered != probe.selected {
        errors = errors.saturating_add(1);
    }

    Ok(ProbeReport {
        media_time: probe.core.media_time(),
        loop_wall: initial.wall,
        drift_ms: (initial.media_end - initial.media_start - initial.wall) * 1000.0,
        video_frames: media.video_frames,
        audio_blocks: media.audio_blocks,
        audio_frames: media.audio_frames,
        selected_frames: probe.selected,
        rendered_frames: probe.rendered,
        present: probe.present,
        wait: probe.wait,
        decision_drops: probe.decision_drops,
        p50_ms: initial.p50_ms,
        p99_ms: initial.p99_ms,
        width: probe.width,
        height: probe.height,
        rgba_len: probe.rgba_len,
        errors,
        eof: probe.eof,
        video,
        queued: probe.core.video_queue_len(),
        queued_bytes: probe.core.video_queue_bytes(),
        media,
        last_error,
        seeks,
    })
}

struct Window {
    wall: f64,
    media_start: f64,
    media_end: f64,
    selected: u64,
    rendered: u64,
    late: u64,
    superseded: u64,
    p50_ms: f64,
    p99_ms: f64,
}

struct Probe<'a> {
    media: MediaSource,
    core: &'a mut PlaybackCore,
    video: MediaVideoSource,
    renderer: OffscreenRenderer,
    refresh_hz: f64,
    selected: u64,
    rendered: u64,
    present: u64,
    wait: u64,
    decision_drops: u64,
    width: u32,
    height: u32,
    rgba_len: usize,
    run_errors: usize,
    eof: bool,
}

impl Probe<'_> {
    fn play_for(&mut self, seconds: f64) -> Result<Window, ProbeError> {
        let tick = Duration::from_secs_f64(1.0 / self.refresh_hz);
        let started = Instant::now();
        let media_start = self.core.media_time();
        let deadline = started + Duration::from_secs_f64(seconds.max(0.0));
        let counters_before = self.core.video_counters();
        let mut selected = 0u64;
        let mut rendered = 0u64;
        let mut intervals = Vec::new();
        let mut last_selected = None;

        while Instant::now() < deadline {
            // Keep the audio-master clock close to wall time. Pumping a fixed
            // refresh slice would feed whole chunks and run the clock ahead.
            let played = self.core.media_time() - media_start;
            let lag = started.elapsed().as_secs_f64() - played;
            if !self.eof && lag > 0.001 {
                let slice = Duration::from_secs_f64(lag.min(AUDIO_SLICE.as_secs_f64()));
                match self.core.run_for(slice) {
                    Ok(report) => self.eof = report.eof,
                    Err(error) => {
                        eprintln!("audio pump error: {error}");
                        self.run_errors = self.run_errors.saturating_add(1);
                        break;
                    }
                }
            }
            let max_pts = self.core.media_time() + VIDEO_LEAD;
            self.video.push_until(self.core, max_pts);
            let now = Instant::now();
            while let Some(frame) = self.core.next_video_frame(now) {
                self.selected = self.selected.saturating_add(1);
                selected = selected.saturating_add(1);
                match self.core.video_present_decision(now, &frame) {
                    PresentAction::Present => self.present = self.present.saturating_add(1),
                    PresentAction::WaitUntil(_) => self.wait = self.wait.saturating_add(1),
                    PresentAction::Drop => {
                        self.decision_drops = self.decision_drops.saturating_add(1);
                        self.run_errors = self.run_errors.saturating_add(1);
                    }
                }
                self.render_frame(&frame)?;
                self.rendered = self.rendered.saturating_add(1);
                rendered = rendered.saturating_add(1);
                if let Some(previous) = last_selected {
                    intervals.push(now.duration_since(previous).as_secs_f64() * 1000.0);
                }
                last_selected = Some(now);
            }
            if self.eof {
                break;
            }
            if let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
                std::thread::sleep(tick.min(remaining));
            }
        }

        let counters_after = self.core.video_counters();
        Ok(Window {
            wall: started.elapsed().as_secs_f64(),
            media_start,
            media_end: self.core.media_time(),
            selected,
            rendered,
            late: counters_after.late.saturating_sub(counters_before.late),
            superseded: counters_after
                .superseded
                .saturating_sub(counters_before.superseded),
            p50_ms: percentile(&mut intervals, 0.50),
            p99_ms: percentile(&mut intervals, 0.99),
        })
    }

    fn seek(&mut self, target: f64) -> Result<SeekReport, ProbeError> {
        let generation_before = self.core.video_generation();
        let events = self.core.command(PlaybackCommand::Seek(target));
        let requested = events
            .iter()
            .find_map(|event| match event {
                PlaybackEvent::SeekRequested(_, generation) => Some(*generation),
                _ => None,
            })
            .ok_or_else(|| ProbeError::Playback(format!("seek {target} not requested")))?;
        let completed = self.core.command(PlaybackCommand::CompleteSeek(requested));
        if !completed.contains(&PlaybackEvent::SeekCompleted) {
            return Err(ProbeError::Playback(format!("seek {target} not completed")));
        }

        let outcome = self
            .media
            .stats()
            .last_seek
            .ok_or_else(|| ProbeError::Adapter(format!("seek {target}: no outcome")))?;
        let generation_after = self.core.video_generation();
        let queue_cleared = self.core.video_queue_len() == 0 && self.core.video_queue_bytes() == 0;
        let first = self
            .video
            .next_frame_checked()
            .map_err(|error| ProbeError::Adapter(error.to_string()))?;
        let first_video_pts = first.as_ref().map(|frame| frame.pts);
        let first_audio_pts = outcome
            .first_audio_pts
            .map(|ticks| ticks as f64 * self.media.audio_tick());
        let mut pre_seek_frames = 0u64;

        match first {
            Some(frame) => {
                if frame.pts < target - SEEK_TOLERANCE {
                    pre_seek_frames = pre_seek_frames.saturating_add(1);
                    self.run_errors = self.run_errors.saturating_add(1);
                }
                let generation = self.core.video_generation();
                self.core.push_video_frame(frame, generation);
            }
            None => self.run_errors = self.run_errors.saturating_add(1),
        }
        if first_video_pts.is_none_or(|pts| pts < target - SEEK_TOLERANCE || pts > target + 1.0) {
            self.run_errors = self.run_errors.saturating_add(1);
        }
        if first_audio_pts.is_none_or(|pts| pts < target - SEEK_TOLERANCE || pts > target + 1.0) {
            self.run_errors = self.run_errors.saturating_add(1);
        }
        if !queue_cleared || generation_after <= generation_before {
            self.run_errors = self.run_errors.saturating_add(1);
        }

        Ok(SeekReport {
            target,
            actual: outcome.actual_seconds,
            exact: outcome.exact,
            first_video_pts,
            first_audio_pts,
            preroll_frames: outcome.preroll_frames_discarded,
            generation_before,
            generation_after,
            queue_cleared,
            pre_seek_frames,
            selected: 0,
            rendered: 0,
            late: 0,
            superseded: 0,
            post_wall: 0.0,
            p50_ms: 0.0,
            p99_ms: 0.0,
        })
    }

    fn render_frame(&mut self, frame: &VideoFrame) -> Result<(), ProbeError> {
        let rgba = self
            .renderer
            .render_yuv(
                frame.width as u32,
                frame.height as u32,
                &frame.y,
                &frame.u,
                &frame.v,
                frame.stride,
                frame.width / 2,
                ColorSpace::Bt709Limited,
            )
            .map_err(ProbeError::Render)?;
        self.check_rgba(&rgba, frame.width, frame.height);
        Ok(())
    }

    fn check_rgba(&mut self, rgba: &[u8], width: usize, height: usize) {
        let expected = width.saturating_mul(height).saturating_mul(4);
        if rgba.len() != expected {
            self.run_errors = self.run_errors.saturating_add(1);
            return;
        }
        if self.rgba_len == 0 {
            self.rgba_len = rgba.len();
            self.width = width as u32;
            self.height = height as u32;
        }
        for (index, pixel) in rgba.as_chunks::<4>().0.iter().enumerate() {
            if index % 1024 == 0 && pixel[3] != 255 {
                self.run_errors = self.run_errors.saturating_add(1);
                return;
            }
        }
    }
}

fn percentile(values: &mut [f64], q: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(f64::total_cmp);
    let index = ((values.len() - 1) as f64 * q).round() as usize;
    values[index.min(values.len() - 1)]
}

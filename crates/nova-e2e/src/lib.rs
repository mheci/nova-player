#![forbid(unsafe_code)]
//! Headless end-to-end playback probe.
//!
//! Opens a local file through [`nova_media_playback`], drives the
//! [`nova_playback`] clock one refresh at a time, and converts every selected
//! frame to RGBA with the surface-free [`nova_render::offscreen`] path. No
//! window, surface, audio device or display setting is touched.

use nova_media_playback::{MediaAudioSource, MediaSource, MediaStats, MediaVideoSource};
use nova_playback::{
    AudioSource, PlaybackCommand, PlaybackCore, PlaybackEvent, PresentAction, SineSource,
    VideoCounters, VideoFrame,
};
use nova_render::gpu::RenderError;
use nova_render::offscreen::{ColorSpace, OffscreenRenderer};
use std::collections::VecDeque;
use std::fmt;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Default renderer refresh period handed to the playback core.
pub const REFRESH_HZ: f64 = 240.0;
/// Playback window after each seek.
pub const POST_SEEK_SECONDS: f64 = 1.0;
/// Admission lead for decoded video.
const VIDEO_LEAD: f64 = 0.05;
/// One frame at 24 fps, with a little room for demux/decoder ordering.
const SEEK_TOLERANCE: f64 = 0.1;
/// Pixel-check cadence: first selected frame, then every 24 (about one second
/// at 24 fps); all other selected frames render on GPU without a readback.
const READBACK_EVERY: u64 = 24;
/// Spin the last fraction of a millisecond so refresh deadlines are not lost
/// to the platform sleep granularity.
const SPIN_WINDOW: Duration = Duration::from_micros(750);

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
    pub audio_gap_frames: u64,
    pub selected_frames: u64,
    pub rendered_frames: u64,
    pub readbacks: u64,
    pub pixel_checks: u64,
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
    let channels = media.channels();
    let sample_rate = media.sample_rate();
    if channels == 0 || sample_rate == 0 {
        return Err(ProbeError::Playback(
            "media has no audio configuration".into(),
        ));
    }
    let audio = media.audio();
    let video = media.video();
    // The core's own source is never run: the probe feeds media audio itself
    // and reports the exact played frames through the audio-master hook.
    let core = PlaybackCore::headless(
        Box::new(SineSource::new(sample_rate, channels, 440.0)),
        Duration::from_secs_f64(1.0 / options.refresh_hz),
    )
    .map_err(|error| ProbeError::Playback(error.to_string()))?;
    let (render_tx, render_rx) = mpsc::channel();
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    let render_join = std::thread::spawn(move || render_worker(render_rx, ready_tx));
    match ready_rx.recv() {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            let _ = render_join.join();
            return Err(ProbeError::Render(error));
        }
        Err(_) => {
            let _ = render_join.join();
            return Err(ProbeError::Render(RenderError::Other(
                "render worker exited during setup".into(),
            )));
        }
    }
    let mut probe = Probe {
        media,
        core,
        audio,
        video,
        render_tx,
        render_join: Some(render_join),
        refresh_hz: options.refresh_hz,
        channels,
        sample_rate,
        audio_buffer: Vec::new(),
        clock_samples: 0,
        sample_carry: 0.0,
        selected: 0,
        rendered: 0,
        readbacks: 0,
        pixel_checks: 0,
        present: 0,
        wait: 0,
        decision_drops: 0,
        pending: VecDeque::new(),
        audio_gap_frames: 0,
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
    if probe.readbacks == 0 && probe.selected > 0 {
        errors = errors.saturating_add(1);
    }

    Ok(ProbeReport {
        media_time: probe.core.media_time(),
        loop_wall: initial.wall,
        drift_ms: (initial.media_end - initial.media_start - initial.wall) * 1000.0,
        video_frames: media.video_frames,
        audio_blocks: media.audio_blocks,
        audio_frames: media.audio_frames,
        audio_gap_frames: probe.audio_gap_frames,
        selected_frames: probe.selected,
        rendered_frames: probe.rendered,
        readbacks: probe.readbacks,
        pixel_checks: probe.pixel_checks,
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

struct PendingFrame {
    frame: VideoFrame,
    present_at: Instant,
}

enum RenderCommand {
    Frame { frame: VideoFrame, check: bool },
    Flush { done: SyncSender<RenderSummary> },
    Shutdown,
}

#[derive(Default)]
struct RenderSummary {
    rendered: u64,
    readbacks: u64,
    pixel_checks: u64,
    errors: usize,
    width: u32,
    height: u32,
    rgba_len: usize,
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

struct Probe {
    media: MediaSource,
    core: PlaybackCore,
    audio: MediaAudioSource,
    video: MediaVideoSource,
    render_tx: mpsc::Sender<RenderCommand>,
    render_join: Option<JoinHandle<()>>,
    refresh_hz: f64,
    channels: usize,
    sample_rate: u32,
    audio_buffer: Vec<f32>,
    /// Frames reported to the core since the last seek epoch.
    clock_samples: u64,
    /// Fractional frames carried between refresh ticks.
    sample_carry: f64,
    selected: u64,
    rendered: u64,
    readbacks: u64,
    pixel_checks: u64,
    present: u64,
    wait: u64,
    decision_drops: u64,
    pending: VecDeque<PendingFrame>,
    audio_gap_frames: u64,
    width: u32,
    height: u32,
    rgba_len: usize,
    run_errors: usize,
    eof: bool,
}

impl Probe {
    fn play_for(&mut self, seconds: f64) -> Result<Window, ProbeError> {
        let tick = Duration::from_secs_f64(1.0 / self.refresh_hz);
        let tick_secs = tick.as_secs_f64();
        let started = Instant::now();
        let media_start = self.core.media_time();
        let deadline = started + Duration::from_secs_f64(seconds.max(0.0));
        let counters_before = self.core.video_counters();
        let mut selected = 0u64;
        let mut rendered = 0u64;
        let mut intervals = Vec::new();
        let mut last_selected = None;
        let mut last_tick = started;
        let mut next_tick = started + tick;
        let mut tick_remaining = tick_secs;
        let mut pending_wall = 0.0f64;

        loop {
            // Wake for the refresh, or earlier for a deferred presentation
            // deadline, never for a media advance larger than one refresh.
            let wake = if pending_wall > 1e-6 {
                Instant::now()
            } else {
                self.pending
                    .front()
                    .map_or(next_tick, |pending| pending.present_at.min(next_tick))
                    .min(deadline)
            };
            sleep_until(wake);
            let now = Instant::now();
            // Account for the wake even when it lands past the deadline, so
            // the end-of-window catch-up can repay a slow iteration.
            pending_wall += now.duration_since(last_tick).as_secs_f64();
            last_tick = now;
            if now >= deadline {
                break;
            }
            // Spend wall time into the current refresh budget. A slow
            // readback leaves a remainder that the next iterations repay,
            // one refresh at a time.
            let advance = pending_wall.min(tick_remaining);
            pending_wall -= advance;
            tick_remaining -= advance;
            self.advance_audio(now, advance);
            // Selection is a refresh event. Presentation-deadline wakes may
            // advance audio by a fraction of a refresh, but they must not
            // shift the selection cadence.
            let tick_complete = tick_remaining <= 1e-6;
            if tick_complete {
                let max_pts = self.core.media_time() + VIDEO_LEAD;
                self.video.push_until(&mut self.core, max_pts);
                let now = Instant::now();
                while let Some(frame) = self.core.next_video_frame(now) {
                    self.selected = self.selected.saturating_add(1);
                    selected = selected.saturating_add(1);
                    match self.core.video_present_decision(now, &frame) {
                        PresentAction::Present => {
                            self.present = self.present.saturating_add(1);
                            self.pending.push_back(PendingFrame {
                                frame,
                                present_at: now,
                            });
                        }
                        PresentAction::WaitUntil(present_at) => {
                            self.wait = self.wait.saturating_add(1);
                            self.pending.push_back(PendingFrame { frame, present_at });
                        }
                        PresentAction::Drop => {
                            self.decision_drops = self.decision_drops.saturating_add(1);
                            self.run_errors = self.run_errors.saturating_add(1);
                        }
                    }
                    if let Some(previous) = last_selected {
                        intervals.push(now.duration_since(previous).as_secs_f64() * 1000.0);
                    }
                    last_selected = Some(now);
                }
            }
            self.drain_pending(Instant::now(), false, &mut rendered)?;
            if self.eof {
                break;
            }

            if tick_complete {
                tick_remaining = tick_secs;
                next_tick += tick;
                let after = Instant::now();
                if next_tick <= after {
                    // Recover without adding a full refresh: the next
                    // iterations spend one refresh each until caught up.
                    next_tick = after;
                }
            }
        }
        // Repay any wall time a slow readback or CPU stall left unspent.
        // Each pass is still capped at one refresh.
        while pending_wall > 1e-6 && !self.eof {
            let take = pending_wall.min(tick_secs);
            pending_wall -= take;
            self.advance_audio(Instant::now(), take);
        }
        // The pacing window ends here; flushing presentation-deadline frames
        // after the deadline must not be counted as media-time drift.
        let wall = started.elapsed().as_secs_f64();
        let media_end = self.core.media_time();
        self.drain_pending(Instant::now(), true, &mut rendered)?;
        self.flush_renderer(rendered)?;

        let counters_after = self.core.video_counters();
        Ok(Window {
            wall,
            media_start,
            media_end,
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

    fn drain_pending(
        &mut self,
        now: Instant,
        flush: bool,
        rendered: &mut u64,
    ) -> Result<(), ProbeError> {
        while let Some(front) = self.pending.front() {
            if !flush && front.present_at > now {
                break;
            }
            let pending = self
                .pending
                .pop_front()
                .expect("front checked immediately above");
            let check = self.rendered.is_multiple_of(READBACK_EVERY);
            self.queue_frame(pending.frame, check);
            self.rendered = self.rendered.saturating_add(1);
            *rendered = rendered.saturating_add(1);
        }
        Ok(())
    }
    /// Feed exactly the frames that elapsed during one refresh and report them
    /// to the core clock. The feeder's 512-frame chunks are bypassed so media
    /// time cannot jump several refreshes in one iteration.
    fn advance_audio(&mut self, now: Instant, elapsed: f64) {
        if self.eof || elapsed <= 0.0 {
            return;
        }
        let exact = elapsed * f64::from(self.sample_rate) + self.sample_carry;
        let frames = exact.floor() as usize;
        self.sample_carry = exact - frames as f64;
        if frames == 0 {
            return;
        }
        let len = frames.saturating_mul(self.channels);
        if self.audio_buffer.len() != len {
            self.audio_buffer.resize(len, 0.0);
        }
        let got = self.audio.produce(&mut self.audio_buffer);
        if got < frames {
            self.audio_gap_frames = self.audio_gap_frames.saturating_add((frames - got) as u64);
        }
        self.clock_samples = self.clock_samples.saturating_add(got as u64);
        if !self
            .core
            .report_played_samples(now, self.clock_samples, self.sample_rate)
        {
            self.run_errors = self.run_errors.saturating_add(1);
        }
        if got == 0 && self.audio.is_eof() {
            self.eof = true;
        }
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

        // `PlaybackCore` seeks its own (unused) source; the real shared demuxer
        // is seeked here, after the core has rebased its clock and generation.
        self.media.seek(target);
        self.clock_samples = 0;
        self.sample_carry = 0.0;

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

    fn queue_frame(&mut self, frame: VideoFrame, check: bool) {
        if self
            .render_tx
            .send(RenderCommand::Frame { frame, check })
            .is_err()
        {
            self.run_errors = self.run_errors.saturating_add(1);
        }
    }

    /// Wait for the render thread to finish the window's frames and collect its
    /// pixel-check counters. This runs after the pacing window, so a slow
    /// 1080p readback cannot stall selection or drift the clock.
    fn flush_renderer(&mut self, rendered: u64) -> Result<(), ProbeError> {
        let (done, wait) = mpsc::sync_channel(1);
        if self.render_tx.send(RenderCommand::Flush { done }).is_err() {
            self.run_errors = self.run_errors.saturating_add(1);
            return Ok(());
        }
        let summary = wait.recv().map_err(|_| {
            ProbeError::Render(RenderError::Other("render worker did not flush".into()))
        })?;
        if summary.rendered != rendered {
            self.run_errors = self.run_errors.saturating_add(1);
        }
        self.readbacks = self.readbacks.saturating_add(summary.readbacks);
        self.pixel_checks = self.pixel_checks.saturating_add(summary.pixel_checks);
        self.run_errors = self.run_errors.saturating_add(summary.errors);
        if summary.rgba_len > 0 {
            self.rgba_len = summary.rgba_len;
            self.width = summary.width;
            self.height = summary.height;
        }
        Ok(())
    }

    fn shutdown_renderer(&mut self) {
        let _ = self.render_tx.send(RenderCommand::Shutdown);
        if let Some(handle) = self.render_join.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        self.shutdown_renderer();
    }
}

fn render_worker(rx: Receiver<RenderCommand>, ready: SyncSender<Result<(), RenderError>>) {
    let renderer = match OffscreenRenderer::new() {
        Ok(renderer) => renderer,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    if let Err(error) = warm_renderer(&renderer) {
        let _ = ready.send(Err(error));
        return;
    }
    if ready.send(Ok(())).is_err() {
        return;
    }

    let mut summary = RenderSummary::default();
    while let Ok(command) = rx.recv() {
        match command {
            RenderCommand::Frame { frame, check } => {
                if check {
                    match renderer.render_yuv(
                        frame.width as u32,
                        frame.height as u32,
                        &frame.y,
                        &frame.u,
                        &frame.v,
                        frame.stride,
                        frame.width / 2,
                        ColorSpace::Bt709Limited,
                    ) {
                        Ok(rgba) => {
                            summary.readbacks = summary.readbacks.saturating_add(1);
                            summary.pixel_checks = summary.pixel_checks.saturating_add(1);
                            let expected =
                                frame.width.saturating_mul(frame.height).saturating_mul(4);
                            if summary.rgba_len == 0 {
                                summary.width = frame.width as u32;
                                summary.height = frame.height as u32;
                                summary.rgba_len = rgba.len();
                            }
                            if rgba.len() != expected
                                || rgba.as_chunks::<4>().0.iter().any(|pixel| pixel[3] != 255)
                            {
                                summary.errors = summary.errors.saturating_add(1);
                            }
                        }
                        Err(_) => summary.errors = summary.errors.saturating_add(1),
                    }
                } else if renderer
                    .render_yuv_no_readback(
                        frame.width as u32,
                        frame.height as u32,
                        &frame.y,
                        &frame.u,
                        &frame.v,
                        frame.stride,
                        frame.width / 2,
                        ColorSpace::Bt709Limited,
                    )
                    .is_err()
                {
                    summary.errors = summary.errors.saturating_add(1);
                }
                summary.rendered = summary.rendered.saturating_add(1);
            }
            RenderCommand::Flush { done } => {
                let out = std::mem::take(&mut summary);
                let _ = done.send(out);
            }
            RenderCommand::Shutdown => break,
        }
    }
}

/// Compile the pipeline and warm the readback path before the pacing clock
/// starts, so first-frame shader setup is not charged as media drift.
fn warm_renderer(renderer: &OffscreenRenderer) -> Result<(), RenderError> {
    let y = [16u8; 4];
    let u = [128u8; 1];
    let v = [128u8; 1];
    renderer
        .render_yuv(2, 2, &y, &u, &v, 2, 1, ColorSpace::Bt709Limited)
        .map(|_| ())
}

/// Sleep until `deadline`, spinning the last `SPIN_WINDOW` so the refresh
/// cadence is not quantized by the platform timer.
fn sleep_until(deadline: Instant) {
    let now = Instant::now();
    if deadline <= now {
        return;
    }
    if let Some(wake) = deadline.checked_sub(SPIN_WINDOW) {
        if wake > now {
            std::thread::sleep(wake - now);
        }
    }
    while Instant::now() < deadline {
        std::hint::spin_loop();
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

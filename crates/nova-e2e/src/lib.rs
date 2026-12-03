#![forbid(unsafe_code)]
//! Headless end-to-end playback probe.
//!
//! Opens a local file through [`nova_media_playback`], drives
//! [`nova_playback`] on its headless audio path, and converts one selected
//! frame to RGBA with the surface-free [`nova_render::offscreen`] path. No
//! window, surface, audio device or display setting is touched.

use nova_media_playback::MediaSource;
use nova_playback::{AudioSource, PlaybackCore};
use nova_render::gpu::RenderError;
use nova_render::offscreen::{ColorSpace, OffscreenRenderer};
use std::fmt;
use std::time::{Duration, Instant};

/// Renderer refresh period handed to the playback core.
pub const REFRESH_HZ: f64 = 240.0;
/// Audio pump slice cap. The feeder produces whole 512-frame chunks
/// (~10.7 ms at 48 kHz), so finer slicing only pushes the clock ahead.
const AUDIO_SLICE: Duration = Duration::from_millis(50);
/// Admission lead for decoded video, matching the playback probe.
const VIDEO_LEAD: f64 = 0.05;

#[derive(Debug)]
pub enum ProbeError {
    Open(String),
    Playback(String),
    Render(RenderError),
}

impl fmt::Display for ProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Open(message) => write!(f, "open failed: {message}"),
            Self::Playback(message) => write!(f, "playback setup failed: {message}"),
            Self::Render(error) => write!(f, "offscreen render failed: {error}"),
        }
    }
}

impl std::error::Error for ProbeError {}

/// What one run decoded, selected and rendered.
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeReport {
    pub media_time: f64,
    pub video_frames: u64,
    pub audio_blocks: u64,
    pub audio_frames: u64,
    pub selected_frames: u64,
    pub width: u32,
    pub height: u32,
    pub rgba_len: usize,
    pub errors: usize,
    pub eof: bool,
}

/// Play one file for up to `seconds` and render the first selected frame.
pub fn run_probe(path: &str, seconds: f64) -> Result<ProbeReport, ProbeError> {
    let media = MediaSource::open(path).map_err(|error| ProbeError::Open(error.to_string()))?;
    let mut core = PlaybackCore::headless(
        Box::new(media.audio()) as Box<dyn AudioSource>,
        Duration::from_secs_f64(1.0 / REFRESH_HZ),
    )
    .map_err(|error| ProbeError::Playback(error.to_string()))?;
    let mut video = media.video();
    let renderer = OffscreenRenderer::new().map_err(ProbeError::Render)?;

    let tick = Duration::from_secs_f64(1.0 / REFRESH_HZ);
    let started = Instant::now();
    let deadline = started + Duration::from_secs_f64(seconds.max(0.0));
    let mut errors = 0usize;
    let mut selected = 0u64;
    let mut eof = false;
    let mut rendered: Option<(u32, u32, usize)> = None;

    while Instant::now() < deadline {
        // Keep the audio-master clock close to wall time. Pumping a fixed
        // 1/240 slice would feed whole chunks and run the clock ahead.
        let lag = started.elapsed().as_secs_f64() - core.media_time();
        if !eof && lag > 0.001 {
            let slice = Duration::from_secs_f64(lag.min(AUDIO_SLICE.as_secs_f64()));
            match core.run_for(slice) {
                Ok(report) => eof = report.eof,
                Err(error) => {
                    eprintln!("audio pump error: {error}");
                    errors += 1;
                    break;
                }
            }
        }
        let max_pts = core.media_time() + VIDEO_LEAD;
        video.push_until(&mut core, max_pts);
        let now = Instant::now();
        while let Some(frame) = core.next_video_frame(now) {
            selected += 1;
            if rendered.is_none() {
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
                rendered = Some((frame.width as u32, frame.height as u32, rgba.len()));
            }
        }
        if eof {
            break;
        }
        if let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            std::thread::sleep(tick.min(remaining));
        }
    }

    let stats = media.stats();
    errors += (stats.demux_errors
        + stats.seek_errors
        + stats.queue_full
        + stats.dropped_video_frames
        + stats.dropped_audio_blocks) as usize;
    let (width, height, rgba_len) = rendered.unwrap_or((0, 0, 0));
    Ok(ProbeReport {
        media_time: core.media_time(),
        video_frames: stats.video_frames,
        audio_blocks: stats.audio_blocks,
        audio_frames: stats.audio_frames,
        selected_frames: selected,
        width,
        height,
        rgba_len,
        errors,
        eof,
    })
}

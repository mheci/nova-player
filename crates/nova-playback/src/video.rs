//! Owned YUV420p frames and the bounded hand-off into the playback core.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoFrameError {
    ZeroDimension,
    OddDimension,
    InvalidStride,
    PlaneTooSmall,
    Overflow,
}

impl fmt::Display for VideoFrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::ZeroDimension => "video dimensions must be non-zero",
            Self::OddDimension => "YUV420p dimensions must be even",
            Self::InvalidStride => "stride must be even and at least the width",
            Self::PlaneTooSmall => "plane is smaller than its dimensions require",
            Self::Overflow => "frame size overflows usize",
        };
        f.write_str(message)
    }
}

impl std::error::Error for VideoFrameError {}

/// One owned YUV420p frame. Planes are separate allocations; `stride` is the
/// luma row pitch. Chroma is half-sized in both axes and tightly packed.
#[derive(Debug, Clone, PartialEq)]
pub struct VideoFrame {
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
    pub width: usize,
    pub height: usize,
    pub stride: usize,
    pub pts: f64,
}

impl VideoFrame {
    pub fn new(
        width: usize,
        height: usize,
        stride: usize,
        pts: f64,
        y: Vec<u8>,
        u: Vec<u8>,
        v: Vec<u8>,
    ) -> Result<Self, VideoFrameError> {
        let frame = Self {
            y,
            u,
            v,
            width,
            height,
            stride,
            pts,
        };
        frame.validate()?;
        Ok(frame)
    }

    /// A tightly packed neutral frame, for synthetic sources and tests.
    pub fn solid(width: usize, height: usize, pts: f64) -> Result<Self, VideoFrameError> {
        check_dimensions(width, height, width)?;
        let chroma = (width / 2)
            .checked_mul(height / 2)
            .ok_or(VideoFrameError::Overflow)?;
        let luma = width.checked_mul(height).ok_or(VideoFrameError::Overflow)?;
        Self::new(
            width,
            height,
            width,
            pts,
            vec![16; luma],
            vec![128; chroma],
            vec![128; chroma],
        )
    }

    /// Total owned payload bytes. Saturating so malformed frames cannot panic.
    pub fn byte_len(&self) -> usize {
        self.y
            .len()
            .saturating_add(self.u.len())
            .saturating_add(self.v.len())
    }

    pub fn validate(&self) -> Result<(), VideoFrameError> {
        check_dimensions(self.width, self.height, self.stride)?;
        let luma = self
            .stride
            .checked_mul(self.height)
            .ok_or(VideoFrameError::Overflow)?;
        if self.y.len() < luma {
            return Err(VideoFrameError::PlaneTooSmall);
        }
        let chroma = (self.width / 2)
            .checked_mul(self.height / 2)
            .ok_or(VideoFrameError::Overflow)?;
        if self.u.len() < chroma || self.v.len() < chroma {
            return Err(VideoFrameError::PlaneTooSmall);
        }
        Ok(())
    }
}

fn check_dimensions(width: usize, height: usize, stride: usize) -> Result<(), VideoFrameError> {
    if width == 0 || height == 0 {
        return Err(VideoFrameError::ZeroDimension);
    }
    if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(VideoFrameError::OddDimension);
    }
    if stride < width || !stride.is_multiple_of(2) {
        return Err(VideoFrameError::InvalidStride);
    }
    Ok(())
}

/// Decoded video producer. The media adapter implements this and owns its
/// decoder; the core only accepts frames through `push_video_frame`.
pub trait VideoSource {
    fn next_frame(&mut self) -> Result<Option<VideoFrame>, VideoFrameError>;

    /// Restart production at a media position. Default restarts at zero.
    fn seek(&mut self, _media_seconds: f64) {}
}

/// Cumulative queue/Present diagnostics. `superseded` counts frames replaced
/// by a newer selection (including equal-PTS duplicates); `late` counts frames
/// retired because their media time passed beyond the late window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VideoCounters {
    pub pushed: u64,
    pub accepted: u64,
    pub selected: u64,
    pub superseded: u64,
    pub late: u64,
    pub rejected: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoQueueLimits {
    pub max_frames: usize,
    pub max_bytes: usize,
}

impl Default for VideoQueueLimits {
    fn default() -> Self {
        Self {
            max_frames: 16,
            max_bytes: 64 * 1024 * 1024,
        }
    }
}

/// Deterministic YUV420p source at a fixed frame rate, used by the probe.
#[derive(Debug, Clone)]
pub struct SyntheticVideoSource {
    width: usize,
    height: usize,
    fps: f64,
    duration: f64,
    next: usize,
}

impl SyntheticVideoSource {
    pub fn new(width: usize, height: usize, fps: f64) -> Self {
        let fps = if fps.is_finite() && fps > 0.0 {
            fps
        } else {
            1.0
        };
        Self {
            width,
            height,
            fps,
            duration: f64::INFINITY,
            next: 0,
        }
    }

    pub fn with_duration(mut self, seconds: f64) -> Self {
        self.duration = if seconds.is_finite() {
            seconds.max(0.0)
        } else {
            f64::INFINITY
        };
        self
    }
}

impl VideoSource for SyntheticVideoSource {
    fn next_frame(&mut self) -> Result<Option<VideoFrame>, VideoFrameError> {
        let pts = self.next as f64 / self.fps;
        if pts >= self.duration {
            return Ok(None);
        }
        let mut frame = VideoFrame::solid(self.width, self.height, pts)?;
        frame.y.fill((self.next % 251) as u8);
        self.next += 1;
        Ok(Some(frame))
    }

    fn seek(&mut self, media_seconds: f64) {
        let seconds = if media_seconds.is_finite() {
            media_seconds.max(0.0)
        } else {
            0.0
        };
        self.next = (seconds * self.fps).floor() as usize;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(width: usize, height: usize, stride: usize) -> VideoFrame {
        let y = vec![0; stride * height];
        let chroma = (width / 2) * (height / 2);
        VideoFrame {
            y,
            u: vec![0; chroma],
            v: vec![0; chroma],
            width,
            height,
            stride,
            pts: 0.0,
        }
    }

    #[test]
    fn rejects_bad_dimensions_and_stride() {
        assert_eq!(
            VideoFrame::solid(0, 8, 0.0).unwrap_err(),
            VideoFrameError::ZeroDimension
        );
        assert_eq!(
            VideoFrame::solid(7, 8, 0.0).unwrap_err(),
            VideoFrameError::OddDimension
        );
        assert_eq!(
            VideoFrame::solid(8, 7, 0.0).unwrap_err(),
            VideoFrameError::OddDimension
        );
        assert_eq!(
            frame(8, 8, 6).validate(),
            Err(VideoFrameError::InvalidStride)
        );
        assert_eq!(
            frame(8, 8, 9).validate(),
            Err(VideoFrameError::InvalidStride)
        );
        assert!(frame(8, 8, 10).validate().is_ok(), "padded stride is valid");
    }

    #[test]
    fn rejects_short_planes_and_counts_bytes() {
        let mut f = frame(8, 8, 8);
        f.u.truncate(15);
        assert_eq!(f.validate(), Err(VideoFrameError::PlaneTooSmall));
        let f = frame(8, 8, 8);
        assert_eq!(f.byte_len(), 96);
    }

    #[test]
    fn synthetic_source_is_seekable_and_finite() {
        let mut source = SyntheticVideoSource::new(16, 16, 24.0).with_duration(0.1);
        let first = source.next_frame().unwrap().unwrap();
        assert!(approx(first.pts, 0.0));
        let second = source.next_frame().unwrap().unwrap();
        assert!(approx(second.pts, 1.0 / 24.0));
        assert_ne!(first.y, second.y);
        source.seek(0.05);
        let seeked = source.next_frame().unwrap().unwrap();
        assert!(approx(seeked.pts, 1.0 / 24.0));
        while source.next_frame().unwrap().is_some() {}
        assert!(source.next_frame().unwrap().is_none());
    }

    fn approx(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }
}

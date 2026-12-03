use std::f64::consts::TAU;
use std::ops::RangeInclusive;

/// A producer of interleaved f32 frames. `Send` lets a media-backed source be
/// moved with the playback core onto a decode worker thread.
pub trait AudioSource: Send {
    fn channels(&self) -> usize;
    fn sample_rate(&self) -> u32;

    /// Write interleaved frames into `out`; return frames written.
    fn produce(&mut self, out: &mut [f32]) -> usize;

    /// atempo: advance the source by `speed` frames per produced frame. The
    /// default ignores it, which is correct for a source already time-stretched.
    fn set_speed(&mut self, _speed: f64) {}

    /// Speeds this source can render with pitch preserved. The playback core
    /// clamps transport changes to this range so the clock and the rendered
    /// tempo cannot disagree. The default matches the transport clamp.
    fn speed_range(&self) -> RangeInclusive<f64> {
        0.05..=16.0
    }

    /// Restart at a media position. The default restarts at the beginning;
    /// future demuxer-backed sources override this with a real seek.
    fn seek(&mut self, _media_seconds: f64) {}

    /// True once the source has no more frames, so the feeder can stop at EOF
    /// instead of waiting for a prefill that will never arrive.
    fn is_eof(&self) -> bool {
        false
    }

    /// Effective atempo speed, exposed for diagnostics and tests.
    fn speed(&self) -> f64 {
        1.0
    }
}

/// Deterministic interleaved sine, used by the probe and the headless tests.
#[derive(Debug, Clone)]
pub struct SineSource {
    sample_rate: u32,
    channels: usize,
    frequency: f64,
    duration: Option<f64>,
    /// Source frames in media time (already includes atempo speed). Kept as
    /// f64 so sub-1x speeds eventually finish a finite source.
    position: f64,
    speed: f64,
}

impl SineSource {
    pub fn new(sample_rate: u32, channels: usize, frequency: f64) -> Self {
        Self {
            sample_rate,
            channels: channels.max(1),
            frequency,
            duration: None,
            position: 0.0,
            speed: 1.0,
        }
    }

    pub fn with_duration(mut self, seconds: f64) -> Self {
        self.duration = Some(seconds.max(0.0));
        self
    }

    pub fn position(&self) -> u64 {
        self.position.round() as u64
    }
}

impl AudioSource for SineSource {
    fn channels(&self) -> usize {
        self.channels
    }

    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn produce(&mut self, out: &mut [f32]) -> usize {
        let ch = self.channels;
        let mut frames = out.len() / ch;
        if let Some(duration) = self.duration {
            let total = (duration * f64::from(self.sample_rate)).ceil();
            // Ceil the remainder so a sub-1x speed can still land exactly on
            // EOF instead of stalling one frame short of the total.
            frames = frames.min((total - self.position).ceil().max(0.0) as usize);
        }
        for f in 0..frames {
            let t = (self.position + f as f64) / f64::from(self.sample_rate);
            let value = (t * self.frequency * TAU).sin() as f32 * 0.2;
            for sample in &mut out[f * ch..(f + 1) * ch] {
                *sample = value;
            }
        }
        // atempo: each produced frame advances media by `speed` source frames.
        self.position += frames as f64 * self.speed;
        frames
    }

    fn set_speed(&mut self, speed: f64) {
        if speed.is_finite() && speed > 0.0 {
            self.speed = speed.clamp(0.05, 16.0);
        }
    }

    fn seek(&mut self, media_seconds: f64) {
        let position = if media_seconds.is_finite() {
            media_seconds.max(0.0)
        } else {
            0.0
        };
        self.position = position * f64::from(self.sample_rate);
    }

    fn is_eof(&self) -> bool {
        self.duration
            .is_some_and(|seconds| self.position >= (seconds * f64::from(self.sample_rate)).ceil())
    }

    fn speed(&self) -> f64 {
        self.speed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sine_is_interleaved_and_seekable() {
        let mut s = SineSource::new(48_000, 2, 440.0);
        let mut buf = [0.0f32; 8];
        assert_eq!(s.produce(&mut buf), 4);
        assert_eq!(buf[0], buf[1]);
        assert_eq!(buf[2], buf[3]);
        s.seek(1.0);
        assert_eq!(s.position(), 48_000);
    }

    #[test]
    fn atempo_advances_position_twice_as_fast() {
        let mut s = SineSource::new(48_000, 2, 440.0);
        s.set_speed(2.0);
        let mut buf = vec![0.0f32; 512 * 2];
        assert_eq!(s.produce(&mut buf), 512);
        assert_eq!(s.position(), 1024);
    }

    #[test]
    fn half_speed_reaches_exact_eof() {
        let mut s = SineSource::new(48_000, 1, 440.0).with_duration(0.1);
        s.set_speed(0.5);
        let mut buf = vec![0.0f32; 512];
        let mut produced = 0usize;
        while !s.is_eof() && produced < 20_000 {
            let n = s.produce(&mut buf);
            assert!(n > 0, "source stalled before EOF");
            produced += n;
        }
        assert!(s.is_eof());
        assert_eq!(s.position(), 4_800);
    }

    #[test]
    fn duration_caps_frames() {
        let mut s = SineSource::new(48_000, 1, 440.0).with_duration(0.01);
        let mut buf = vec![0.0f32; 1024];
        assert_eq!(s.produce(&mut buf), 480);
        assert_eq!(s.produce(&mut buf), 0);
    }
}

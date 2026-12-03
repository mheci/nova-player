use crate::error::AudioError;
use rubato::{
    audioadapter_buffers::direct::InterleavedSlice, Fft, FixedSync, Resampler as RubatoResampler,
};
use std::f64;

pub struct Resampler {
    inner: Fft<f32>,
    channels: usize,
    src_rate: u32,
    dst_rate: u32,
    pending: Vec<f32>,
}

impl Resampler {
    pub fn new(
        src_rate: u32,
        dst_rate: u32,
        channels: usize,
        chunk_size: usize,
    ) -> Result<Self, AudioError> {
        if channels == 0 {
            return Err(AudioError::InvalidConfig("channels must be > 0".into()));
        }
        if src_rate == 0 || dst_rate == 0 {
            return Err(AudioError::InvalidConfig("rates must be > 0".into()));
        }
        let cs = chunk_size.max(64);
        let inner = Fft::<f32>::new(
            src_rate as usize,
            dst_rate as usize,
            cs,
            channels,
            FixedSync::Input,
        )
        .map_err(|e| AudioError::Resampler(e.to_string()))?;
        Ok(Self {
            inner,
            channels,
            src_rate,
            dst_rate,
            pending: Vec::new(),
        })
    }

    /// Ratio of output frames to input frames.
    pub fn ratio(&self) -> f64 {
        self.dst_rate as f64 / self.src_rate as f64
    }

    fn process_chunk(&mut self, chunk: &[f32], frames_in: usize) -> Result<Vec<f32>, AudioError> {
        let out_cap_frames = self.inner.output_frames_max();
        let mut out_buf = vec![0.0f32; out_cap_frames * self.channels];
        let input_adapter = InterleavedSlice::new(chunk, self.channels, frames_in)
            .map_err(|e| AudioError::Resampler(e.to_string()))?;
        let mut output_adapter =
            InterleavedSlice::new_mut(&mut out_buf, self.channels, out_cap_frames)
                .map_err(|e| AudioError::Resampler(e.to_string()))?;
        let (_in_read, frames_written) = self
            .inner
            .process_into_buffer(&input_adapter, &mut output_adapter, None)
            .map_err(|e| AudioError::Resampler(e.to_string()))?;
        out_buf.truncate(frames_written * self.channels);
        Ok(out_buf)
    }

    /// Feed input interleaved samples; returns resampled interleaved output.
    pub fn push(&mut self, input: &[f32]) -> Result<Vec<f32>, AudioError> {
        self.pending.extend_from_slice(input);
        let mut out = Vec::new();
        let need = self.inner.input_frames_next() * self.channels;
        while self.pending.len() >= need {
            let chunk: Vec<f32> = self.pending.drain(..need).collect();
            out.extend(self.process_chunk(&chunk, need / self.channels)?);
        }
        Ok(out)
    }

    /// Drain the final samples. A full input chunk may have been consumed by
    /// `push` already, so flush always feeds silence to retire the FFT delay;
    /// returning early on empty `pending` would drop that tail. The result may
    /// include up to a couple of chunks of trailing silence.
    pub fn flush(&mut self) -> Result<Vec<f32>, AudioError> {
        let frames_in = self.inner.input_frames_next();
        let need = frames_in * self.channels;
        let mut out = Vec::new();

        // Process any pending input, padding the final partial chunk.
        let mut pending = std::mem::take(&mut self.pending);
        while pending.len() >= need {
            let chunk: Vec<f32> = pending.drain(..need).collect();
            out.extend(self.process_chunk(&chunk, frames_in)?);
        }
        if !pending.is_empty() {
            pending.resize(need, 0.0);
            out.extend(self.process_chunk(&pending, frames_in)?);
        }

        // Retire the resampler delay even when `pending` was empty.
        let zeros = vec![0.0f32; need];
        for _ in 0..4 {
            let produced = self.process_chunk(&zeros, frames_in)?;
            out.extend(produced);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ratio_approx() {
        let r = Resampler::new(44100, 48000, 2, 1024).unwrap();
        let ratio = 48000.0 / 44100.0;
        assert!((r.ratio() - ratio).abs() < 0.05);
    }

    #[test]
    fn identity_passthrough_length() {
        let mut r = Resampler::new(48000, 48000, 1, 256).unwrap();
        let input: Vec<f32> = (0..256).map(|i| (i as f32 * 0.1).sin()).collect();
        let out = r.push(&input).unwrap();
        assert_eq!(out.len(), input.len());
    }

    #[test]
    fn resamples_length() {
        let mut r = Resampler::new(44100, 48000, 1, 1024).unwrap();
        // feed ~1 sec
        let n = 44100;
        let input: Vec<f32> = (0..n)
            .map(|i| (i as f32 / 44100.0 * 440.0 * std::f32::consts::TAU).sin())
            .collect();
        let out = r.push(&input).unwrap();
        // expect ~48000 +/- chunk
        assert!(out.len() > 47000 && out.len() < 49000, "got {}", out.len());
    }

    #[test]
    fn flush_returns_tail() {
        let mut r = Resampler::new(44100, 48000, 1, 256).unwrap();
        let input: Vec<f32> = (0..100).map(|i| (i as f32 * 0.1).sin()).collect();
        let _ = r.push(&input).unwrap();
        let tail = r.flush().unwrap();
        assert!(!tail.is_empty());
    }

    #[test]
    fn flush_drains_short_chunk() {
        let mut r = Resampler::new(44100, 48000, 2, 256).unwrap();
        let input: Vec<f32> = (0..100).map(|i| (i as f32 * 0.1).sin()).collect();
        let out = r.push(&input).unwrap();
        assert!(out.is_empty(), "short chunk is still buffered");
        let tail = r.flush().unwrap();
        assert!(!tail.is_empty(), "short chunk tail must be drained");
        assert_eq!(tail.len() % 2, 0);
    }

    #[test]
    fn flush_drains_full_chunk() {
        let mut r = Resampler::new(44100, 48000, 2, 1024).unwrap();
        let input: Vec<f32> = (0..1024).map(|i| (i as f32 * 0.1).sin()).collect();
        let out = r.push(&input).unwrap();
        let tail = r.flush().unwrap();
        assert!(
            !tail.is_empty(),
            "1024-frame chunk must drain (push produced {} samples)",
            out.len()
        );
        assert_eq!(tail.len() % 2, 0);
    }

    #[test]
    fn continuity() {
        let mut r = Resampler::new(44100, 48000, 1, 512).unwrap();
        let mut phase = 0.0f32;
        let mut prev_last = 0.0f32;
        let mut first = true;
        for _ in 0..4 {
            let chunk: Vec<f32> = (0..512)
                .map(|_| {
                    let v = (phase * std::f32::consts::TAU * 440.0 / 44100.0).sin();
                    phase += 1.0;
                    v
                })
                .collect();
            let out = r.push(&chunk).unwrap();
            if !out.is_empty() {
                if !first {
                    // no huge jump between chunks
                    assert!((out[0] - prev_last).abs() < 0.5);
                }
                first = false;
                prev_last = *out.last().unwrap();
            }
        }
    }
}

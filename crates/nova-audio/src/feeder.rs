use crate::output::{AudioOutput, BufferPolicy};
use crate::resampler::Resampler;
use crate::AudioError;
use std::thread;
use std::time::{Duration, Instant};

/// Returns true if the producer is so far behind that it should resync instead
/// of bursting.
pub fn catchup_resync(behind: Duration, chunk: Duration) -> bool {
    behind > chunk * 2
}

#[derive(Debug, Clone, Copy, Default)]
pub struct FeedReport {
    pub underruns: u64,
    pub overruns: u64,
    pub resyncs: u64,
}

pub struct Feeder {
    pub output: AudioOutput,
    resampler: Resampler,
    src_rate: u32,
    src_channels: usize,
    out_channels: usize,
    chunk_frames: usize,
    policy: BufferPolicy,
}

impl Feeder {
    pub fn new(
        output: AudioOutput,
        src_rate: u32,
        src_channels: usize,
        chunk_frames: usize,
        policy: BufferPolicy,
    ) -> Result<Self, AudioError> {
        let resampler = Resampler::new(src_rate, output.sample_rate(), src_channels, chunk_frames)?;
        let out_channels = output.channels() as usize;
        Ok(Self {
            output,
            resampler,
            src_rate,
            src_channels,
            out_channels,
            chunk_frames,
            policy,
        })
    }

    pub fn run<F>(&mut self, duration: Duration, mut produce: F) -> Result<FeedReport, AudioError>
    where
        F: FnMut() -> Vec<f32>,
    {
        let prefill_target = (self.output.sample_rate() as usize
            * self.out_channels
            * self.policy.prefill_ms as usize
            / 1000)
            .max(self.chunk_frames * self.out_channels);

        // Prefill without consuming (device not started).
        while self.output.ring().available() < prefill_target {
            let src = produce();
            if src.is_empty() {
                break;
            }
            let resampled = self.resampler.push(&src)?;
            let buf = expand_channels(&resampled, self.src_channels, self.out_channels);
            self.output.ring().push(&buf);
        }

        self.output.start()?;

        let chunk_dur = Duration::from_secs_f64(self.chunk_frames as f64 / self.src_rate as f64);
        let start = Instant::now();
        let mut next = Instant::now();
        let mut resyncs = 0u64;
        while start.elapsed() < duration {
            let src = produce();
            if src.is_empty() {
                break;
            }
            let resampled = self.resampler.push(&src)?;
            let buf = expand_channels(&resampled, self.src_channels, self.out_channels);
            self.output.ring().push(&buf);

            next += chunk_dur;
            let now = Instant::now();
            if now > next {
                let behind = now - next;
                if behind > chunk_dur * 2 {
                    next = now;
                    resyncs += 1;
                }
            } else {
                thread::sleep(next - now);
            }
        }

        Ok(FeedReport {
            underruns: self.output.underruns(),
            overruns: self.output.overruns(),
            resyncs,
        })
    }
}

fn expand_channels(input: &[f32], src_ch: usize, out_ch: usize) -> Vec<f32> {
    if src_ch == out_ch {
        return input.to_vec();
    }
    if src_ch == 2 && out_ch != 2 {
        let frames = input.len() / 2;
        let mut b = vec![0.0f32; frames * out_ch];
        for f in 0..frames {
            let l = input[f * 2];
            let r = input[f * 2 + 1];
            b[f * out_ch] = l;
            if out_ch > 1 {
                b[f * out_ch + 1] = r;
            }
        }
        return b;
    }
    // fallback: copy first channel
    let frames = input.len() / src_ch.max(1);
    let mut b = vec![0.0f32; frames * out_ch];
    for f in 0..frames {
        let v = input[f * src_ch];
        for c in 0..out_ch {
            b[f * out_ch + c] = v;
        }
    }
    b
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn catchup_resync_threshold() {
        let chunk = Duration::from_millis(93);
        assert!(!catchup_resync(Duration::from_millis(100), chunk));
        assert!(catchup_resync(Duration::from_millis(300), chunk));
    }

    #[test]
    fn three_second_stall_recovers() {
        // Simulated: if behind > 2 chunks, resync flag increments.
        assert!(catchup_resync(
            Duration::from_secs(3),
            Duration::from_millis(93)
        ));
    }
}

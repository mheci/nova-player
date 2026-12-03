use crate::buffer::RingBuffer;
use crate::downmix::to_output_channels;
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
        policy.validate()?;
        if src_rate == 0 || chunk_frames == 0 || src_channels == 0 {
            return Err(AudioError::InvalidConfig(
                "src_rate, chunk_frames and src_channels must be > 0".into(),
            ));
        }

        // Tie the policy to the output's actual ring. Otherwise a prefill
        // larger than the ring can never be reached and prefill hangs.
        let out_rate = output.sample_rate();
        let out_channels = output.channels() as usize;
        let ring_capacity = output.ring().capacity();
        let expected_capacity = policy.capacity_samples(out_rate, out_channels);
        if ring_capacity.abs_diff(expected_capacity) > out_channels {
            return Err(AudioError::InvalidConfig(format!(
                "buffer policy capacity {expected_capacity} samples does not match output ring {ring_capacity} samples"
            )));
        }
        let prefill = policy.prefill_samples(out_rate, out_channels);
        if prefill > ring_capacity.saturating_sub(out_channels.max(1)) {
            return Err(AudioError::InvalidConfig(
                "prefill target leaves no room in the output ring".into(),
            ));
        }

        let resampler = Resampler::new(src_rate, out_rate, src_channels, chunk_frames)?;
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

    /// Feed `duration` of audio. Pacing uses the frames `produce()` actually
    /// returned, so 0, 512 and 8192-frame chunks all stay in real time.
    pub fn run<F>(&mut self, duration: Duration, mut produce: F) -> Result<FeedReport, AudioError>
    where
        F: FnMut() -> Vec<f32>,
    {
        let ring = self.output.ring();
        let prefill_target = self
            .policy
            .prefill_samples(self.output.sample_rate(), self.out_channels);

        // Prefill with the device stopped: there is no consumer yet, so no
        // waiting is needed. Empty chunks are retried until a bounded deadline.
        let prefill_deadline = Instant::now() + Duration::from_secs(5);
        while ring.available() < prefill_target {
            if Instant::now() > prefill_deadline {
                return Err(AudioError::InvalidConfig(
                    "prefill timed out: produce() returned no frames".into(),
                ));
            }
            let src = self.next_chunk(&mut produce)?;
            if src.is_empty() {
                thread::sleep(Duration::from_millis(1));
                continue;
            }
            let resampled = self.resampler.push(&src)?;
            if resampled.is_empty() {
                continue;
            }
            let buf = to_output_channels(&resampled, self.src_channels, self.out_channels);
            push_split(&ring, &buf, self.out_channels, None);
        }

        // Guarded: a device callback started before prefill would underrun.
        self.output.start()?;

        let reference_chunk =
            Duration::from_secs_f64(self.chunk_frames.max(1) as f64 / self.src_rate as f64);
        let start = Instant::now();
        let end = start + duration;
        let mut next = Instant::now();
        let mut resyncs = 0u64;
        let mut stall_since: Option<Instant> = None;

        while Instant::now() < end {
            let src = self.next_chunk(&mut produce)?;
            let frames = src.len() / self.src_channels;
            if frames == 0 {
                // No data this tick: remember the stall, do not burn the
                // timeline. On resumption one resync skips the missed time.
                if stall_since.is_none() {
                    stall_since = Some(Instant::now());
                }
                thread::sleep(Duration::from_millis(1));
                continue;
            }
            if let Some(since) = stall_since.take() {
                if catchup_resync(Instant::now() - since, reference_chunk) {
                    resyncs += 1;
                }
                next = Instant::now();
            }

            let resampled = self.resampler.push(&src)?;
            if !resampled.is_empty() {
                let buf = to_output_channels(&resampled, self.src_channels, self.out_channels);
                // Wait briefly for a device callback to drain a full ring;
                // if it does not, the ring drops the remainder as overruns.
                let wait_until = Instant::now() + Duration::from_millis(5);
                push_split(&ring, &buf, self.out_channels, Some(wait_until));
            }

            // Charge the real wall-clock cost of the frames we were given.
            next += Duration::from_secs_f64(frames as f64 / self.src_rate as f64);
            let now = Instant::now();
            if now > next {
                if catchup_resync(now - next, reference_chunk) {
                    resyncs += 1;
                    next = now;
                }
            } else {
                let sleep_for = (next - now).min(end.saturating_duration_since(now));
                if !sleep_for.is_zero() {
                    thread::sleep(sleep_for);
                }
            }
        }

        Ok(FeedReport {
            underruns: self.output.underruns(),
            overruns: self.output.overruns(),
            resyncs,
        })
    }

    fn next_chunk<F>(&self, produce: &mut F) -> Result<Vec<f32>, AudioError>
    where
        F: FnMut() -> Vec<f32>,
    {
        let src = produce();
        if self.src_channels > 1 && !src.len().is_multiple_of(self.src_channels) {
            return Err(AudioError::InvalidConfig(format!(
                "produce() returned {} samples, not a multiple of {} channels",
                src.len(),
                self.src_channels
            )));
        }
        Ok(src)
    }
}

/// Push whole frames, waiting briefly when the ring is full. The remainder is
/// handed to the ring once so its drop-newest policy counts overruns exactly
/// once; this can never block indefinitely.
fn push_split(ring: &RingBuffer, buf: &[f32], channels: usize, wait_until: Option<Instant>) {
    let mut offset = 0;
    while offset < buf.len() {
        let free = ring.capacity().saturating_sub(ring.available());
        let frames_free = free / channels.max(1);
        if frames_free == 0 {
            match wait_until {
                Some(deadline) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(1));
                    continue;
                }
                _ => {
                    ring.push(&buf[offset..]);
                    return;
                }
            }
        }
        let frames = ((buf.len() - offset) / channels).min(frames_free);
        let n = frames * channels;
        ring.push(&buf[offset..offset + n]);
        offset += n;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn policy() -> BufferPolicy {
        BufferPolicy {
            capacity_ms: 300,
            prefill_ms: 120,
        }
    }

    fn headless(src_channels: usize) -> Feeder {
        Feeder::new(
            AudioOutput::open_headless_with_policy(policy()),
            48_000,
            src_channels,
            512,
            policy(),
        )
        .unwrap()
    }

    fn chunk(frames: usize, channels: usize) -> Vec<f32> {
        vec![0.1f32; frames * channels]
    }

    #[test]
    fn catchup_resync_threshold() {
        let chunk_dur = Duration::from_millis(93);
        assert!(!catchup_resync(Duration::from_millis(100), chunk_dur));
        assert!(catchup_resync(Duration::from_millis(300), chunk_dur));
    }

    #[test]
    fn rejects_non_frame_aligned_produce() {
        let mut feeder = headless(2);
        let result = feeder.run(Duration::from_millis(20), || vec![0.1f32; 3]);
        assert!(matches!(result, Err(AudioError::InvalidConfig(_))));
    }

    #[test]
    fn rejects_policy_ring_mismatch() {
        let out = AudioOutput::open_headless_with_policy(policy()); // 300 ms ring
        let smaller = BufferPolicy {
            capacity_ms: 200,
            prefill_ms: 120,
        };
        assert!(Feeder::new(out, 48_000, 2, 512, smaller).is_err());
    }

    #[test]
    fn paces_by_actual_frames_not_configured_chunk() {
        // 8192 frames at 48 kHz is ~171 ms. In 400 ms only a few produce()
        // calls should happen; pacing by the configured 512 frames would call
        // produce() dozens of times.
        let mut feeder = headless(2);
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        feeder
            .run(Duration::from_millis(400), || {
                c.fetch_add(1, Ordering::Relaxed);
                chunk(8192, 2)
            })
            .unwrap();
        let n = calls.load(Ordering::Relaxed);
        assert!((2..=5).contains(&n), "unexpected produce() calls: {n}");
    }

    #[test]
    fn handles_small_chunks() {
        let mut feeder = headless(2);
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        feeder
            .run(Duration::from_millis(200), || {
                c.fetch_add(1, Ordering::Relaxed);
                chunk(512, 2)
            })
            .unwrap();
        // 512 frames ~= 10.7 ms, so ~20 calls in 200 ms plus prefill.
        assert!(calls.load(Ordering::Relaxed) >= 15);
    }

    #[test]
    fn handles_empty_chunks_then_resumes() {
        let mut feeder = headless(2);
        let ring = feeder.output.ring();
        let target = policy().prefill_samples(48_000, 2);
        let mut stall_until: Option<Instant> = None;
        let report = feeder
            .run(Duration::from_millis(250), || {
                if stall_until.is_none() && ring.available() < target {
                    return chunk(512, 2);
                }
                if stall_until.is_none() {
                    stall_until = Some(Instant::now() + Duration::from_millis(60));
                }
                if Instant::now() < stall_until.unwrap() {
                    Vec::new()
                } else {
                    chunk(512, 2)
                }
            })
            .unwrap();
        assert!(report.resyncs > 0, "a 60 ms stall must resync");
    }

    #[test]
    fn three_second_stall_recovers() {
        let mut feeder = headless(2);
        let ring = feeder.output.ring();
        let target = policy().prefill_samples(48_000, 2);
        let mut stall_until: Option<Instant> = None;
        // Feeder::run itself must survive a 3 s gap without data.
        let report = feeder
            .run(Duration::from_secs(4), || {
                if stall_until.is_none() && ring.available() < target {
                    return chunk(512, 2);
                }
                if stall_until.is_none() {
                    stall_until = Some(Instant::now() + Duration::from_secs(3));
                }
                if Instant::now() < stall_until.unwrap() {
                    Vec::new()
                } else {
                    chunk(512, 2)
                }
            })
            .unwrap();
        assert!(report.resyncs > 0, "a 3 s stall must trigger a resync");
    }

    #[test]
    fn center_channel_is_not_front_left() {
        let mut feeder = headless(6);
        feeder
            .run(Duration::from_millis(150), || {
                let mut b = vec![0.0f32; 512 * 6];
                for f in 0..512 {
                    b[f * 6 + 2] = 1.0; // center only
                }
                b
            })
            .unwrap();
        let ring = feeder.output.ring();
        let mut out = vec![0.0f32; 8192];
        ring.pop_into(&mut out);
        let frame = out
            .as_chunks::<2>()
            .0
            .iter()
            .find(|p| p[0].abs() > 0.5 || p[1].abs() > 0.5)
            .expect("no downmixed center signal found");
        // The resampler rings slightly around the matrix value; the exact
        // coefficient is checked in downmix.rs.
        let expected = std::f32::consts::FRAC_1_SQRT_2;
        assert!((frame[0] - expected).abs() < 0.05, "L={}", frame[0]);
        assert!((frame[1] - expected).abs() < 0.05, "R={}", frame[1]);
    }

    #[test]
    fn surround_channel_is_not_front_left() {
        let mut feeder = headless(6);
        feeder
            .run(Duration::from_millis(150), || {
                let mut b = vec![0.0f32; 512 * 6];
                for f in 0..512 {
                    b[f * 6 + 4] = 1.0; // left surround only
                }
                b
            })
            .unwrap();
        let ring = feeder.output.ring();
        let mut out = vec![0.0f32; 8192];
        ring.pop_into(&mut out);
        let frame = out
            .as_chunks::<2>()
            .0
            .iter()
            .find(|p| p[0].abs() > 0.5 || p[1].abs() > 0.5)
            .expect("no downmixed surround signal found");
        let expected = std::f32::consts::FRAC_1_SQRT_2;
        assert!((frame[0] - expected).abs() < 0.05, "L={}", frame[0]);
        assert!(frame[1].abs() < 0.05, "R={}", frame[1]);
    }
}

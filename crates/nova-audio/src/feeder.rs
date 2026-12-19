use crate::buffer::RingBuffer;
use crate::downmix::{to_output_channels_with_config, DownmixConfig};
use crate::dsp::{AudioDsp, DspProcessor};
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
    /// Frames produced before the device started (prefill). Not played yet.
    pub prefill_frames: u64,
    /// Frames produced after the device started. Headless uses these as the
    /// synthetic consumption signal; a device uses `written_frames`.
    pub played_frames: u64,
    /// Frames actually popped by the device callback during this run.
    pub written_frames: u64,
    /// `produce()` reported EOF; no more data will arrive.
    pub eof: bool,
}

pub struct Feeder {
    pub output: AudioOutput,
    resampler: Resampler,
    dsp: DspProcessor,
    src_rate: u32,
    src_channels: usize,
    out_channels: usize,
    chunk_frames: usize,
    policy: BufferPolicy,
    downmix_config: DownmixConfig,
    /// `produce` reported EOF and the resampler tail was already queued.
    eof: bool,
}

impl Feeder {
    pub fn new(
        output: AudioOutput,
        src_rate: u32,
        src_channels: usize,
        chunk_frames: usize,
        policy: BufferPolicy,
    ) -> Result<Self, AudioError> {
        Self::new_with_dsp(
            output,
            src_rate,
            src_channels,
            chunk_frames,
            policy,
            AudioDsp::default(),
        )
    }

    /// Same as [`Self::new`], with the native EQ/processing chain active from
    /// the first frame (the default config is a bypass).
    pub fn new_with_dsp(
        output: AudioOutput,
        src_rate: u32,
        src_channels: usize,
        chunk_frames: usize,
        policy: BufferPolicy,
        dsp: AudioDsp,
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
        let dsp = DspProcessor::new(dsp, out_rate, out_channels);
        Ok(Self {
            output,
            resampler,
            dsp,
            src_rate,
            src_channels,
            out_channels,
            chunk_frames,
            policy,
            downmix_config: DownmixConfig::itu_bs775(),
            eof: false,
        })
    }

    /// Configure ITU-R BS.775 downmix options (LFE mix, dialogue boost, normalization).
    pub fn set_downmix_config(&mut self, config: DownmixConfig) {
        self.downmix_config = config;
    }

    pub fn downmix_config(&self) -> DownmixConfig {
        self.downmix_config
    }

    /// Samples the ring must hold before the device may start.
    pub fn prefill_target(&self) -> usize {
        self.policy
            .prefill_samples(self.output.sample_rate(), self.out_channels)
    }

    /// Steady-state top-up level: nearly the full ring, with room for one
    /// source chunk so a device tick never drops samples as overruns.
    pub fn fill_target(&self) -> usize {
        let reserve = self.out_channels * 1024;
        self.output
            .ring()
            .capacity()
            .saturating_sub(reserve)
            .max(self.prefill_target())
    }

    /// Live-update the EQ/processing chain. Coefficients change without
    /// clearing the filter history, so a settings change does not click.
    pub fn set_dsp(&mut self, dsp: AudioDsp) {
        let rate = self.output.sample_rate();
        self.dsp.set_config(dsp, rate, self.out_channels);
    }

    /// Downmix then run the native DSP stage on one resampled chunk.
    fn process_chunk(&mut self, resampled: &[f32]) -> Vec<f32> {
        let mut buf = to_output_channels_with_config(
            resampled,
            self.src_channels,
            self.out_channels,
            self.downmix_config,
        );
        self.dsp.process(&mut buf);
        buf
    }

    /// Feed `duration` of audio. Pacing uses the frames `produce()` actually
    /// returned, so 0, 512 and 8192-frame chunks all stay in real time.
    pub fn run<F>(&mut self, duration: Duration, mut produce: F) -> Result<FeedReport, AudioError>
    where
        F: FnMut() -> Vec<f32>,
    {
        self.run_inner(duration, move || Some(produce()), true)
    }

    /// `None` from `produce` means EOF: prefill stops with whatever is queued,
    /// the stream starts with those samples, and the run returns without the
    /// five-second empty-chunk timeout.
    pub fn run_eof<F>(&mut self, duration: Duration, produce: F) -> Result<FeedReport, AudioError>
    where
        F: FnMut() -> Option<Vec<f32>>,
    {
        self.run_inner(duration, produce, true)
    }

    /// Produce `duration` of audio as fast as `produce` supplies it. Headless
    /// playback uses this and lets the host pace the refresh; there is no
    /// device consumer to underrun, and OS sleep granularity must not be
    /// charged to media time.
    pub fn run_eof_unpaced<F>(
        &mut self,
        duration: Duration,
        produce: F,
    ) -> Result<FeedReport, AudioError>
    where
        F: FnMut() -> Option<Vec<f32>>,
    {
        self.run_inner(duration, produce, false)
    }

    fn run_inner<F>(
        &mut self,
        duration: Duration,
        mut produce: F,
        paced: bool,
    ) -> Result<FeedReport, AudioError>
    where
        F: FnMut() -> Option<Vec<f32>>,
    {
        let ring = self.output.ring();
        let prefill_target = self.prefill_target();
        let start_written = ring.written_samples();
        let mut prefill_frames = 0u64;
        let mut played_frames = 0u64;
        let mut eof = self.eof;

        if eof {
            return Ok(self.report(start_written, 0, 0, 0, true));
        }

        // Prefill with the device stopped: there is no consumer yet, so no
        // waiting is needed. Empty chunks are retried until a bounded deadline.
        let prefill_deadline = Instant::now() + Duration::from_secs(5);
        while ring.available() < prefill_target {
            if Instant::now() > prefill_deadline {
                return Err(AudioError::InvalidConfig(
                    "prefill timed out: produce() returned no frames".into(),
                ));
            }
            let Some(src) = self.next_chunk(&mut produce)? else {
                self.eof = true;
                eof = true;
                break;
            };
            if src.is_empty() {
                thread::sleep(Duration::from_millis(1));
                continue;
            }
            let frames = (src.len() / self.src_channels) as u64;
            // Count what entered the pipeline, not just what the FFT emitted
            // immediately: the last chunks can still be inside the resampler.
            prefill_frames += frames;
            let resampled = self.resampler.push(&src)?;
            if resampled.is_empty() {
                continue;
            }
            let buf = self.process_chunk(&resampled);
            push_split(&ring, &buf, self.out_channels, None);
        }

        if eof {
            // A short source cannot fill the prefill target. Retire the
            // resampler tail, then play what arrived instead of waiting for a
            // prefill that will never happen.
            let tail = self.resampler.flush()?;
            if !tail.is_empty() {
                let buf = self.process_chunk(&tail);
                push_split(&ring, &buf, self.out_channels, None);
            }
            self.output.start_partial()?;
            return Ok(self.report(start_written, 0, prefill_frames, played_frames, true));
        }

        // Guarded: a device callback started before prefill would underrun.
        self.output.start()?;

        let reference_chunk =
            Duration::from_secs_f64(self.chunk_frames.max(1) as f64 / self.src_rate as f64);
        let mut resyncs = 0u64;

        if !paced {
            let mut produced = Duration::ZERO;
            while produced < duration {
                let Some(src) = self.next_chunk(&mut produce)? else {
                    self.eof = true;
                    eof = true;
                    break;
                };
                let frames = src.len() / self.src_channels;
                if frames == 0 {
                    break;
                }
                played_frames += frames as u64;
                produced += Duration::from_secs_f64(frames as f64 / f64::from(self.src_rate));
                let resampled = self.resampler.push(&src)?;
                if !resampled.is_empty() {
                    let buf = self.process_chunk(&resampled);
                    push_split(&ring, &buf, self.out_channels, None);
                }
            }
            return Ok(self.report(start_written, 0, prefill_frames, played_frames, eof));
        }

        let start = Instant::now();
        let end = start + duration;
        let mut next = Instant::now();
        let mut stall_since: Option<Instant> = None;

        while Instant::now() < end {
            let Some(src) = self.next_chunk(&mut produce)? else {
                self.eof = true;
                eof = true;
                break;
            };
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

            played_frames += frames as u64;
            let resampled = self.resampler.push(&src)?;
            if !resampled.is_empty() {
                let buf = self.process_chunk(&resampled);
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

        Ok(self.report(start_written, resyncs, prefill_frames, played_frames, eof))
    }

    /// Top the device ring up to `target_samples` without wall pacing. The
    /// device callback is the clock: production may run ahead while the worker
    /// decodes, and the ring absorbs that burst. Starts the stream once the
    /// prefill target is reached (or plays a short source at EOF).
    pub fn fill_eof<F>(
        &mut self,
        target_samples: usize,
        mut produce: F,
    ) -> Result<FeedReport, AudioError>
    where
        F: FnMut() -> Option<Vec<f32>>,
    {
        let ring = self.output.ring();
        let start_written = ring.written_samples();
        let target = target_samples.min(ring.capacity());
        let prefill_target = self.prefill_target();
        let mut prefill_frames = 0u64;
        let mut played_frames = 0u64;

        while !self.eof && ring.available() < target {
            let Some(src) = self.next_chunk(&mut produce)? else {
                self.eof = true;
                let tail = self.resampler.flush()?;
                if !tail.is_empty() {
                    let buf = self.process_chunk(&tail);
                    // The device drains while we queue the tail; wait briefly
                    // so the real samples in front of the silence are kept.
                    push_split(
                        &ring,
                        &buf,
                        self.out_channels,
                        Some(Instant::now() + Duration::from_millis(50)),
                    );
                }
                break;
            };
            if src.is_empty() {
                break;
            }
            let frames = (src.len() / self.src_channels) as u64;
            if self.output.is_playing() {
                played_frames += frames;
            } else {
                prefill_frames += frames;
            }
            let resampled = self.resampler.push(&src)?;
            if !resampled.is_empty() {
                let buf = self.process_chunk(&resampled);
                push_fit(&ring, &buf, self.out_channels);
            }
            if !self.output.is_playing() && ring.available() >= prefill_target {
                self.output.start()?;
            }
        }

        if self.eof && !self.output.is_playing() && ring.available() > 0 {
            // A source shorter than the prefill target still has to play.
            self.output.start_partial()?;
        }

        Ok(self.report(start_written, 0, prefill_frames, played_frames, self.eof))
    }

    /// Drop queued audio, reset the resampler delay line and zero counters.
    /// Requires a paused output: a live device callback could otherwise pop a
    /// slot between the ring's `write` and `read` stores.
    pub fn clear(&mut self) -> Result<(), AudioError> {
        if self.output.is_playing() {
            return Err(AudioError::NotPaused);
        }
        self.output.ring().clear();
        let out_rate = self.output.sample_rate();
        self.resampler = Resampler::new(
            self.src_rate,
            out_rate,
            self.src_channels,
            self.chunk_frames,
        )?;
        self.eof = false;
        self.dsp.reset();
        Ok(())
    }

    fn report(
        &self,
        start_written: u64,
        resyncs: u64,
        prefill_frames: u64,
        played_frames: u64,
        eof: bool,
    ) -> FeedReport {
        let ring = self.output.ring();
        FeedReport {
            underruns: self.output.underruns(),
            overruns: self.output.overruns(),
            resyncs,
            prefill_frames,
            played_frames,
            written_frames: ring.written_samples().saturating_sub(start_written)
                / self.out_channels.max(1) as u64,
            eof,
        }
    }

    fn next_chunk<F>(&self, produce: &mut F) -> Result<Option<Vec<f32>>, AudioError>
    where
        F: FnMut() -> Option<Vec<f32>>,
    {
        let Some(src) = produce() else {
            return Ok(None);
        };
        if self.src_channels > 1 && !src.len().is_multiple_of(self.src_channels) {
            return Err(AudioError::InvalidConfig(format!(
                "produce() returned {} samples, not a multiple of {} channels",
                src.len(),
                self.src_channels
            )));
        }
        Ok(Some(src))
    }
}

/// Push only the whole frames that fit; the caller keeps the ring below
/// `fill_target` so a normal chunk never reaches this limit.
fn push_fit(ring: &RingBuffer, buf: &[f32], channels: usize) {
    let free = ring.capacity().saturating_sub(ring.available()) / channels.max(1);
    let frames = (buf.len() / channels.max(1)).min(free);
    if frames > 0 {
        ring.push(&buf[..frames * channels.max(1)]);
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
    fn clear_drops_queued_samples_and_counters() {
        let mut feeder = headless(2);
        feeder
            .run(Duration::from_millis(150), || chunk(512, 2))
            .unwrap();
        let ring = feeder.output.ring();
        assert!(ring.available() > 0);
        assert!(ring.pushed_samples() > 0);

        // The guard rejects a clear while the callback is live.
        assert!(feeder.output.is_playing());
        assert_eq!(feeder.clear(), Err(AudioError::NotPaused));
        assert!(ring.available() > 0);

        feeder.output.pause();
        feeder.clear().unwrap();
        assert_eq!(ring.available(), 0);
        assert_eq!(ring.pushed_samples(), 0);
        assert_eq!(ring.overruns(), 0);
        assert_eq!(ring.underruns(), 0);

        // Only the new tag may be queued after the reset.
        feeder
            .run(Duration::from_millis(100), || vec![0.25f32; 512 * 2])
            .unwrap();
        let mut out = vec![0.0f32; 4096];
        ring.pop_into(&mut out);
        // The resampler ramps up from zero; the point is that no pre-clear
        // 1.0-tagged sample survives, and the new tag does arrive.
        assert!(
            out.iter().all(|s| s.abs() < 0.5),
            "stale pre-clear sample found: {:?}",
            &out[..16]
        );
        assert!(out.iter().any(|s| (*s - 0.25).abs() < 0.1));
    }

    #[test]
    fn run_eof_short_source_returns_without_prefill_timeout() {
        let mut feeder = headless(2);
        let mut frames = 0usize;
        let start = Instant::now();
        let report = feeder
            .run_eof(Duration::from_secs(3), || {
                if frames >= 2400 {
                    return None;
                }
                let n = 512usize.min(2400 - frames);
                frames += n;
                Some(chunk(n, 2))
            })
            .unwrap();
        assert!(report.eof);
        assert!(start.elapsed() < Duration::from_secs(1));
        assert_eq!(report.prefill_frames, 2400);
        assert!(feeder.output.is_playing());
    }

    #[test]
    fn written_frames_count_only_consumed_frames() {
        let mut feeder = headless(2);
        let ring = feeder.output.ring();
        let target = policy().prefill_samples(48_000, 2);
        let mut out = vec![0.0f32; 4096];
        let report = feeder
            .run_eof(Duration::from_millis(250), || {
                // Simulate a device consumer, but only after prefill so the
                // guarded start still sees a full ring.
                if ring.available() >= target {
                    ring.pop_into(&mut out);
                }
                Some(chunk(512, 2))
            })
            .unwrap();
        assert!(report.played_frames > 0);
        assert!(report.written_frames > 0);
        assert!(report.written_frames < report.played_frames * 2);
        assert!(!report.eof);
    }

    #[test]
    fn fill_eof_tops_up_without_pacing_or_overruns() {
        let mut feeder = headless(2);
        let ring = feeder.output.ring();
        let target = feeder.fill_target();
        assert!(target > feeder.prefill_target());
        let started = Instant::now();
        let report = feeder.fill_eof(target, || Some(chunk(512, 2))).unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "fill must not wall-pace 300 ms of audio"
        );
        assert!(ring.available() >= feeder.prefill_target());
        assert!(feeder.output.is_playing());
        assert_eq!(report.overruns, 0);
        assert!(!report.eof);

        // Already at the high-water mark: no push, no overrun.
        let report = feeder.fill_eof(target, || Some(chunk(512, 2))).unwrap();
        assert_eq!(report.overruns, 0);
        assert_eq!(feeder.output.underruns(), 0);
    }

    #[test]
    fn fill_eof_drains_a_short_source_and_starts_partial() {
        let mut feeder = headless(2);
        let mut remaining = 2400usize;
        let report = feeder
            .fill_eof(feeder.fill_target(), || {
                if remaining == 0 {
                    return None;
                }
                let frames = 512.min(remaining);
                remaining -= frames;
                Some(chunk(frames, 2))
            })
            .unwrap();
        assert!(report.eof);
        assert!(feeder.output.is_playing(), "short source must start");
        assert!(feeder.output.ring().available() > 0);
    }

    #[test]
    fn unpaced_run_produces_its_duration_without_sleeping() {
        let mut feeder = headless(2);
        let started = Instant::now();
        let report = feeder
            .run_eof_unpaced(Duration::from_secs(2), || Some(chunk(512, 2)))
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "unpaced run slept for wall time"
        );
        let produced = report.played_frames as f64 / 48_000.0;
        assert!((produced - 2.0).abs() < 0.05, "produced {produced}s");
        assert!(!report.eof);
    }

    #[test]
    fn dsp_stage_runs_on_resampled_frames() {
        // Full-left balance with a left-only source: without the DSP stage the
        // right channel would carry the resampled tone unchanged.
        let dsp = AudioDsp {
            enabled: true,
            balance: -1.0,
            ..AudioDsp::default()
        };
        let mut feeder = Feeder::new_with_dsp(
            AudioOutput::open_headless_with_policy(policy()),
            48_000,
            2,
            512,
            policy(),
            dsp,
        )
        .unwrap();
        feeder
            .run(Duration::from_millis(150), || {
                let mut chunk = vec![0.0f32; 512 * 2];
                for frame in chunk.as_chunks_mut::<2>().0 {
                    frame[0] = 0.5;
                }
                chunk
            })
            .unwrap();
        let ring = feeder.output.ring();
        let mut out = vec![0.0f32; 8192];
        ring.pop_into(&mut out);
        let active = out
            .as_chunks::<2>()
            .0
            .iter()
            .filter(|frame| frame[0].abs() > 0.1)
            .collect::<Vec<_>>();
        assert!(!active.is_empty(), "no left signal reached the ring");
        assert!(
            active.iter().all(|frame| frame[1].abs() < 0.01),
            "right channel was not silenced by balance"
        );
    }

    #[test]
    fn eq_applies_after_five_one_downmix() {
        // 5.1 center-only tone at 1 kHz: the downmixed stereo pair must still
        // carry the +12 dB EQ boost at that band.
        fn output_rms(gain_db: f32) -> f64 {
            let dsp = AudioDsp {
                enabled: true,
                eq_bands_db: std::array::from_fn(|index| if index == 5 { gain_db } else { 0.0 }),
                ..AudioDsp::default()
            };
            let mut feeder = Feeder::new_with_dsp(
                AudioOutput::open_headless_with_policy(policy()),
                48_000,
                6,
                512,
                policy(),
                dsp,
            )
            .unwrap();
            feeder
                .run(Duration::from_millis(300), || {
                    let mut chunk = vec![0.0f32; 512 * 6];
                    for frame in 0..512 {
                        let phase = 2.0 * std::f64::consts::PI * 1000.0 * frame as f64 / 48_000.0;
                        chunk[frame * 6 + 2] = (0.25 * phase.sin()) as f32; // center
                    }
                    chunk
                })
                .unwrap();
            let ring = feeder.output.ring();
            let mut out = vec![0.0f32; 16_384];
            ring.pop_into(&mut out);
            let settled = &out[2048..];
            (settled.iter().map(|s| (*s as f64).powi(2)).sum::<f64>() / settled.len() as f64).sqrt()
        }
        let flat = output_rms(0.0);
        let boosted = output_rms(12.0);
        let ratio = boosted / flat;
        assert!(
            (ratio - 4.0).abs() < 0.6,
            "downmixed EQ ratio {ratio:.2}, expected ~4"
        );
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

    #[test]
    fn downmix_config_lfe_fold_in_propagates_through_feeder() {
        let mut feeder = headless(6);
        feeder.set_downmix_config(DownmixConfig::itu_bs775().with_lfe(0.5));
        assert_eq!(feeder.downmix_config().lfe_mix, 0.5);
        feeder
            .run_eof_unpaced(Duration::from_millis(150), || {
                let mut b = vec![0.0f32; 512 * 6];
                for f in 0..512 {
                    b[f * 6 + 3] = 0.8; // LFE only
                }
                Some(b)
            })
            .unwrap();
        let ring = feeder.output.ring();
        let mut out = vec![0.0f32; 8192];
        ring.pop_into(&mut out);
        let frame = out
            .as_chunks::<2>()
            .0
            .iter()
            .find(|p| p[0].abs() > 0.3 && p[1].abs() > 0.3)
            .expect("expected LFE energy folded into stereo output");
        assert!((frame[0] - 0.4).abs() < 0.06, "L={}", frame[0]);
        assert!((frame[1] - 0.4).abs() < 0.06, "R={}", frame[1]);
    }
}

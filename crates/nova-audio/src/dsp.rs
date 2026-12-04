//! Native audio DSP for the Rust feeder: 10-band graphic EQ, bass/treble
//! shelves, stereo balance, make-up/normalization gain, a feed-forward
//! compressor and a peak limiter.
//!
//! This is the stage that replaces mpv `--af=equalizer,...` chains for the
//! native backend. It runs on already resampled, already downmixed interleaved
//! f32 frames, so the same curve applies to mono, stereo and 5.1/7.1 sources.
//! Coefficients follow the RBJ Audio EQ cookbook; filter state is per channel.

/// Ten octave-spaced centers, matching the app's EQ model.
pub const EQ_BAND_FREQUENCIES_HZ: [u32; 10] =
    [31, 62, 125, 250, 500, 1000, 2000, 4000, 8000, 16000];
pub const EQ_BAND_COUNT: usize = EQ_BAND_FREQUENCIES_HZ.len();
const FILTERS_PER_CHANNEL: usize = EQ_BAND_COUNT + 2; // graphic EQ + bass + treble

/// Feed-forward compressor. Detection uses the peak across all channels so a
/// stereo image does not shift when gain is reduced.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompressorConfig {
    pub enabled: bool,
    pub threshold_db: f32,
    /// 1 is no compression; 4 means 4 dB in above threshold becomes 1 dB out.
    pub ratio: f32,
    pub knee_db: f32,
    pub attack_ms: f32,
    pub release_ms: f32,
    pub makeup_db: f32,
}

impl Default for CompressorConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            threshold_db: -18.0,
            ratio: 3.0,
            knee_db: 6.0,
            attack_ms: 10.0,
            release_ms: 120.0,
            makeup_db: 0.0,
        }
    }
}

/// Plain, `Copy` handoff config. `nova-audio` never reads settings files; the
/// app converts its validated EQ/processing models into this struct.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioDsp {
    /// Gates EQ, bass/treble and balance. Gain/compressor/limiter are no-ops
    /// at their defaults and always run, so normalization survives a flat EQ.
    pub enabled: bool,
    /// dB per band, indexed like [`EQ_BAND_FREQUENCIES_HZ`].
    pub eq_bands_db: [f32; EQ_BAND_COUNT],
    pub preamp_db: f32,
    pub bass_db: f32,
    pub treble_db: f32,
    /// -1 = full left, 0 = center, 1 = full right.
    pub balance: f32,
    /// Normalization/boost gain applied before the limiter (dB).
    pub gain_db: f32,
    pub compressor: CompressorConfig,
    /// Hard ceiling at +/-1.0 after all gains.
    pub limiter: bool,
}

impl Default for AudioDsp {
    fn default() -> Self {
        Self {
            enabled: false,
            eq_bands_db: [0.0; EQ_BAND_COUNT],
            preamp_db: 0.0,
            bass_db: 0.0,
            treble_db: 0.0,
            balance: 0.0,
            gain_db: 0.0,
            compressor: CompressorConfig::default(),
            limiter: false,
        }
    }
}

/// Transposed direct-form II biquad. Coefficients are normalized by `a0`;
/// `z1`/`z2` are f64 so low bands stay stable at high sample rates.
#[derive(Debug, Clone, Copy)]
struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl Biquad {
    fn identity() -> Self {
        Self {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    /// Rebuild coefficients without touching `z1`/`z2`, so a live settings
    /// change does not reset the delay lines (no discontinuity/click).
    fn retune(&mut self, b0: f64, b1: f64, b2: f64, a0: f64, a1: f64, a2: f64) {
        self.b0 = b0 / a0;
        self.b1 = b1 / a0;
        self.b2 = b2 / a0;
        self.a1 = a1 / a0;
        self.a2 = a2 / a0;
    }

    #[inline]
    fn process(&mut self, x: f32) -> f32 {
        let x = x as f64;
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y as f32
    }
}

fn peaking(sample_rate: f32, freq: f32, q: f32, gain_db: f32) -> Biquad {
    let mut f = Biquad::identity();
    let w0 = 2.0 * std::f64::consts::PI * freq as f64 / sample_rate as f64;
    let alpha = w0.sin() / (2.0 * q as f64);
    let a = 10.0_f64.powf(gain_db as f64 / 40.0);
    f.retune(
        1.0 + alpha * a,
        -2.0 * w0.cos(),
        1.0 - alpha * a,
        1.0 + alpha / a,
        -2.0 * w0.cos(),
        1.0 - alpha / a,
    );
    f
}

/// RBJ shelf with slope S=1.
fn shelf(sample_rate: f32, freq: f32, gain_db: f32, high: bool) -> Biquad {
    let mut f = Biquad::identity();
    let w0 = 2.0 * std::f64::consts::PI * freq as f64 / sample_rate as f64;
    let a = 10.0_f64.powf(gain_db as f64 / 40.0);
    // alpha = sin(w0)/2 * sqrt((A + 1/A)*(1/S - 1) + 2), with S = 1.
    let alpha = w0.sin() / 2.0 * 2.0_f64.sqrt();
    let cos = w0.cos();
    let (b0, b1, b2, a0, a1, a2) = if high {
        (
            a * ((a + 1.0) + (a - 1.0) * cos + 2.0 * a.sqrt() * alpha),
            -2.0 * a * ((a - 1.0) + (a + 1.0) * cos),
            a * ((a + 1.0) + (a - 1.0) * cos - 2.0 * a.sqrt() * alpha),
            (a + 1.0) - (a - 1.0) * cos + 2.0 * a.sqrt() * alpha,
            2.0 * ((a - 1.0) - (a + 1.0) * cos),
            (a + 1.0) - (a - 1.0) * cos - 2.0 * a.sqrt() * alpha,
        )
    } else {
        (
            a * ((a + 1.0) - (a - 1.0) * cos + 2.0 * a.sqrt() * alpha),
            2.0 * a * ((a - 1.0) - (a + 1.0) * cos),
            a * ((a + 1.0) - (a - 1.0) * cos - 2.0 * a.sqrt() * alpha),
            (a + 1.0) + (a - 1.0) * cos + 2.0 * a.sqrt() * alpha,
            -2.0 * ((a - 1.0) + (a + 1.0) * cos),
            (a + 1.0) + (a - 1.0) * cos - 2.0 * a.sqrt() * alpha,
        )
    };
    f.retune(b0, b1, b2, a0, a1, a2);
    f
}

fn finite_or(value: f32, fallback: f32) -> f32 {
    if value.is_finite() {
        value
    } else {
        fallback
    }
}

/// Compiled, stateful processor. Rebuild it for a new source; use `set_config`
/// for live changes so the filter delay lines survive.
pub struct DspProcessor {
    config: AudioDsp,
    sample_rate: u32,
    channels: usize,
    filters: Vec<Biquad>,
    envelope: f32,
    attack: f32,
    release: f32,
    left_gain: f32,
    right_gain: f32,
    preamp_gain: f32,
}

impl DspProcessor {
    pub fn new(config: AudioDsp, sample_rate: u32, channels: usize) -> Self {
        let sample_rate = sample_rate.max(1);
        let channels = channels.max(1);
        let filters = vec![Biquad::identity(); channels * FILTERS_PER_CHANNEL];
        let mut processor = Self {
            config: AudioDsp::default(),
            sample_rate,
            channels,
            filters,
            envelope: 0.0,
            attack: 0.0,
            release: 0.0,
            left_gain: 1.0,
            right_gain: 1.0,
            preamp_gain: 1.0,
        };
        processor.set_config(config, sample_rate, channels);
        processor
    }

    /// Apply a new config. A rate/layout change resets history; otherwise only
    /// coefficients change, which keeps playback continuous.
    pub fn set_config(&mut self, config: AudioDsp, sample_rate: u32, channels: usize) {
        let sample_rate = sample_rate.max(1);
        let channels = channels.max(1);
        if sample_rate != self.sample_rate || channels != self.channels {
            self.filters
                .resize(channels * FILTERS_PER_CHANNEL, Biquad::identity());
            for filter in &mut self.filters {
                *filter = Biquad::identity();
            }
            self.envelope = 0.0;
            self.sample_rate = sample_rate;
            self.channels = channels;
        }
        let c = sanitize(config);
        self.config = c;

        for channel in 0..channels {
            let base = channel * FILTERS_PER_CHANNEL;
            for (index, gain) in c.eq_bands_db.into_iter().enumerate() {
                let hz = EQ_BAND_FREQUENCIES_HZ[index] as f32;
                self.filters[base + index] = peaking(sample_rate as f32, hz, 1.0, gain);
            }
            self.filters[base + EQ_BAND_COUNT] = shelf(sample_rate as f32, 100.0, c.bass_db, false);
            self.filters[base + EQ_BAND_COUNT + 1] =
                shelf(sample_rate as f32, 5000.0, c.treble_db, true);
        }

        let balance = c.balance;
        self.left_gain = (1.0 - balance.max(0.0)).clamp(0.0, 1.0);
        self.right_gain = (1.0 + balance.min(0.0)).clamp(0.0, 1.0);
        self.preamp_gain = 10.0_f32.powf((c.preamp_db + c.gain_db) / 20.0).min(64.0);
        let comp = c.compressor;
        self.attack = one_pole(comp.attack_ms, sample_rate as f32);
        self.release = one_pole(comp.release_ms, sample_rate as f32);
    }

    /// Clear filter state and compressor envelope (seek / source change).
    pub fn reset(&mut self) {
        for filter in &mut self.filters {
            *filter = Biquad::identity();
        }
        self.envelope = 0.0;
    }

    /// Process interleaved frames in place. A trailing partial frame is left
    /// untouched.
    pub fn process(&mut self, samples: &mut [f32]) {
        let channels = self.channels;
        let c = self.config;
        if c == AudioDsp::default() {
            return;
        }
        let gain_linear = self.preamp_gain;
        let compressor = c.compressor.enabled;
        for frame in samples.chunks_exact_mut(channels) {
            if c.enabled {
                for (channel, sample) in frame.iter_mut().enumerate() {
                    let mut value = *sample;
                    let base = channel * FILTERS_PER_CHANNEL;
                    for filter in &mut self.filters[base..base + FILTERS_PER_CHANNEL] {
                        value = filter.process(value);
                    }
                    if channel == 0 {
                        value *= self.left_gain;
                    } else if channel == 1 {
                        value *= self.right_gain;
                    }
                    *sample = value;
                }
            }

            let mut gain = gain_linear;
            if compressor {
                let mut peak = 0.0f32;
                for &sample in frame.iter() {
                    peak = peak.max(sample.abs());
                }
                let coefficient = if peak > self.envelope {
                    self.attack
                } else {
                    self.release
                };
                self.envelope += coefficient * (peak - self.envelope);
                gain *= 10.0_f32.powf(
                    (gain_reduction_db(self.envelope, &c.compressor) + c.compressor.makeup_db)
                        / 20.0,
                );
            }

            for sample in frame.iter_mut() {
                let mut value = *sample * gain;
                if c.limiter {
                    value = value.clamp(-1.0, 1.0);
                }
                *sample = if value.is_finite() { value } else { 0.0 };
            }
        }
    }
}

fn one_pole(time_ms: f32, sample_rate: f32) -> f32 {
    let time = (finite_or(time_ms, 10.0) / 1000.0).max(0.000001);
    (1.0 - (-1.0 / (time * sample_rate)).exp()).clamp(0.0, 1.0)
}

#[inline]
fn gain_reduction_db(envelope: f32, compressor: &CompressorConfig) -> f32 {
    if envelope <= f32::EPSILON {
        return 0.0;
    }
    let level = 20.0 * envelope.log10();
    let ratio = compressor.ratio.max(1.0);
    let knee = compressor.knee_db.max(0.001);
    let over = level - compressor.threshold_db;
    if over <= -knee * 0.5 {
        0.0
    } else if over >= knee * 0.5 {
        -over * (1.0 - 1.0 / ratio)
    } else {
        -(over + knee * 0.5).powi(2) / (2.0 * knee) * (1.0 - 1.0 / ratio)
    }
}

/// Settings cross a JSON boundary, so NaN/infinite or absurd values become
/// safe no-ops rather than NaN audio or unstable filters.
fn sanitize(config: AudioDsp) -> AudioDsp {
    let mut clean = config;
    clean.eq_bands_db =
        std::array::from_fn(|index| finite_or(config.eq_bands_db[index], 0.0).clamp(-24.0, 24.0));
    clean.preamp_db = finite_or(config.preamp_db, 0.0).clamp(-24.0, 24.0);
    clean.bass_db = finite_or(config.bass_db, 0.0).clamp(-24.0, 24.0);
    clean.treble_db = finite_or(config.treble_db, 0.0).clamp(-24.0, 24.0);
    clean.balance = finite_or(config.balance, 0.0).clamp(-1.0, 1.0);
    clean.gain_db = finite_or(config.gain_db, 0.0).clamp(-60.0, 36.0);
    clean.compressor.threshold_db =
        finite_or(config.compressor.threshold_db, -18.0).clamp(-60.0, 0.0);
    clean.compressor.ratio = finite_or(config.compressor.ratio, 3.0).clamp(1.0, 20.0);
    clean.compressor.knee_db = finite_or(config.compressor.knee_db, 6.0).clamp(0.0, 24.0);
    clean.compressor.makeup_db = finite_or(config.compressor.makeup_db, 0.0).clamp(-24.0, 24.0);
    clean.compressor.attack_ms = finite_or(config.compressor.attack_ms, 10.0).clamp(0.1, 200.0);
    clean.compressor.release_ms = finite_or(config.compressor.release_ms, 120.0).clamp(1.0, 2000.0);
    clean
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn config() -> AudioDsp {
        AudioDsp {
            enabled: true,
            ..AudioDsp::default()
        }
    }

    fn tone(hz: f32, seconds: f32, rate: u32) -> Vec<f32> {
        (0..(seconds * rate as f32) as usize)
            .map(|n| {
                0.5 * (2.0 * std::f64::consts::PI * hz as f64 * n as f64 / rate as f64).sin() as f32
            })
            .collect()
    }

    fn rms_over(samples: &[f32], start: usize, end: usize) -> f64 {
        let slice = &samples[start..end.min(samples.len())];
        (slice.iter().map(|s| (*s as f64).powi(2)).sum::<f64>() / slice.len() as f64).sqrt()
    }

    #[test]
    fn flat_chain_is_transparent() {
        let input = tone(1000.0, 1.0, 48_000);
        let mut output = input.clone();
        DspProcessor::new(config(), 48_000, 1).process(&mut output);
        let skip = 24_000;
        let in_rms = rms_over(&input, skip, input.len());
        let out_rms = rms_over(&output, skip, output.len());
        assert!(
            ((out_rms - in_rms) / in_rms).abs() < 0.01,
            "in={in_rms:.5} out={out_rms:.5}"
        );
    }

    #[test]
    fn ten_band_known_gains_are_applied_at_each_center() {
        let rate = 48_000;
        for (index, &hz) in EQ_BAND_FREQUENCIES_HZ.iter().enumerate() {
            let input = tone(hz as f32, 1.0, rate);
            let mut flat = input.clone();
            DspProcessor::new(config(), rate, 1).process(&mut flat);

            for gain in [12.0_f32, -12.0] {
                let mut cfg = config();
                cfg.eq_bands_db[index] = gain;
                let mut output = input.clone();
                DspProcessor::new(cfg, rate, 1).process(&mut output);
                let skip = rate as usize / 2;
                let expected = 10.0_f64.powf(gain as f64 / 20.0);
                let ratio =
                    rms_over(&output, skip, output.len()) / rms_over(&flat, skip, flat.len());
                assert!(
                    (ratio - expected).abs() <= expected * 0.08,
                    "band {hz} Hz {gain:+.0} dB: ratio {ratio:.3}, expected ~{expected:.3}"
                );
            }
        }
    }

    #[test]
    fn bass_and_treble_shelves_only_move_their_own_range() {
        let rate = 48_000;
        let skip = rate as usize / 2;
        let low = tone(60.0, 1.0, rate);
        let high = tone(6000.0, 1.0, rate);
        let very_high = tone(12_000.0, 1.0, rate);

        let mut flat_high = high.clone();
        let mut flat_very_high = very_high.clone();
        DspProcessor::new(config(), rate, 1).process(&mut flat_high);
        DspProcessor::new(config(), rate, 1).process(&mut flat_very_high);

        let mut bass_cfg = config();
        bass_cfg.bass_db = 12.0;
        let mut boosted = low.clone();
        DspProcessor::new(bass_cfg, rate, 1).process(&mut boosted);
        let gain = rms_over(&boosted, skip, boosted.len()) / rms_over(&low, skip, low.len());
        assert!((gain - 4.0).abs() < 1.0, "bass gain {gain:.3}");

        let mut bass_high = high.clone();
        DspProcessor::new(bass_cfg, rate, 1).process(&mut bass_high);
        let ratio = rms_over(&bass_high, skip, bass_high.len())
            / rms_over(&flat_high, skip, flat_high.len());
        assert!(
            (ratio - 1.0).abs() < 0.2,
            "bass leaked into highs: {ratio:.3}"
        );

        let mut treble_cfg = config();
        treble_cfg.treble_db = 12.0;
        let mut bright = very_high.clone();
        DspProcessor::new(treble_cfg, rate, 1).process(&mut bright);
        let gain = rms_over(&bright, skip, bright.len())
            / rms_over(&flat_very_high, skip, flat_very_high.len());
        assert!((gain - 4.0).abs() < 1.0, "treble gain {gain:.3}");
    }

    #[test]
    fn balance_pans_a_stereo_signal() {
        let mut stereo = vec![0.0f32; 48_000 * 2];
        for sample in stereo.chunks_exact_mut(2) {
            sample[0] = 0.5;
        }
        let mut cfg = config();
        cfg.balance = -1.0; // full left: the right channel must be silenced
        DspProcessor::new(cfg, 48_000, 2).process(&mut stereo);
        let skip = 24_000 * 2;
        let left = stereo[skip..]
            .iter()
            .step_by(2)
            .take(1000)
            .copied()
            .collect::<Vec<_>>();
        let right = stereo[skip..]
            .iter()
            .skip(1)
            .step_by(2)
            .take(1000)
            .copied()
            .collect::<Vec<_>>();
        let mean_abs = |values: &[f32]| {
            values.iter().map(|value| value.abs()).sum::<f32>() / values.len() as f32
        };
        assert!(
            (mean_abs(&left) - 0.5).abs() < 1e-3,
            "left = {}",
            mean_abs(&left)
        );
        assert!(
            mean_abs(&right) < 1e-6,
            "right leaked: {}",
            mean_abs(&right)
        );
    }

    #[test]
    fn compressor_reduces_loud_signals() {
        let input = tone(1000.0, 1.0, 48_000);
        let mut cfg = config();
        cfg.compressor.enabled = true;
        cfg.compressor.threshold_db = -24.0;
        cfg.compressor.ratio = 4.0;
        cfg.compressor.knee_db = 0.001;
        let mut compressed = input.clone();
        DspProcessor::new(cfg, 48_000, 1).process(&mut compressed);
        let skip = 24_000;
        let ratio =
            rms_over(&compressed, skip, compressed.len()) / rms_over(&input, skip, input.len());
        assert!(
            ratio < 0.75,
            "compressor barely reduced the signal: {ratio:.3}"
        );
    }

    #[test]
    fn limiter_prevents_clipping_after_gain() {
        let mut cfg = config();
        cfg.gain_db = 24.0; // 16x
        cfg.limiter = true;
        let mut samples = vec![0.9f32; 4096];
        DspProcessor::new(cfg, 48_000, 2).process(&mut samples);
        assert!(samples.iter().all(|s| s.abs() <= 1.0));
        assert!(samples.iter().any(|s| *s > 0.99));
    }

    #[test]
    fn non_finite_settings_are_sanitized() {
        let mut cfg = config();
        cfg.eq_bands_db[0] = f32::NAN;
        cfg.gain_db = f32::INFINITY;
        cfg.balance = f32::NEG_INFINITY;
        cfg.compressor.enabled = true;
        let mut samples = tone(1000.0, 0.2, 48_000);
        DspProcessor::new(cfg, 48_000, 1).process(&mut samples);
        assert!(samples.iter().all(|s| s.is_finite()));
    }

    #[test]
    fn cpu_cost_of_a_fully_loaded_chain() {
        let rate = 48_000;
        let frames = rate * 10;
        let mut cfg = config();
        for (index, gain) in [6.0, -3.0, 2.0, -1.0, 0.0, 1.0, -2.0, 3.0, -4.0, 5.0]
            .into_iter()
            .enumerate()
        {
            cfg.eq_bands_db[index] = gain;
        }
        cfg.bass_db = 3.0;
        cfg.treble_db = -2.0;
        cfg.gain_db = -3.0;
        cfg.compressor.enabled = true;
        cfg.limiter = true;
        let mut processor = DspProcessor::new(cfg, rate, 2);
        let mono = tone(1000.0, 10.0, rate);
        let mut stereo = vec![0.0f32; mono.len() * 2];
        for (frame, sample) in mono.iter().enumerate() {
            stereo[frame * 2] = *sample;
            stereo[frame * 2 + 1] = *sample * 0.8;
        }
        let start = Instant::now();
        // 256-sample blocks mirror the feeder's real call pattern.
        for chunk in stereo.chunks_mut(256) {
            processor.process(chunk);
        }
        let elapsed = start.elapsed();
        let ns_per_frame = elapsed.as_nanos() as f64 / frames as f64;
        eprintln!(
            "DSP: {frames} stereo frames in {elapsed:?} ({ns_per_frame:.1} ns/frame, {:.1}x realtime)",
            10.0_f64 / elapsed.as_secs_f64()
        );
        assert!(
            elapsed.as_secs_f64() < 5.0,
            "DSP too slow: {elapsed:?} for 10 s of audio"
        );
    }
}

//! Pure-Rust Audio DSP chains for Nova:
//! - Lock-free, zero-allocation real-time `DspControls` parameter bank for
//!   hardware callback output (10-band graphic/parametric EQ, ReplayGain/preamp,
//!   soft-knee peak limiter, and slewed A/V delay line).
//! - Native feeder `AudioDsp` chain (10-band graphic EQ at 31..16000 Hz,
//!   preamp, bass/treble shelves, stereo balance, normalization gain,
//!   feed-forward soft-knee compressor, and peak limiter).
//!
//! Both modes share [`DspProcessor`] via [`DspInit`] so device callbacks and
//! feeder pipelines use one unified processor type.

use std::f64::consts::PI;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

/// Number of EQ bands (standard ISO 10-band graphic/parametric layout).
pub const EQ_BAND_COUNT: usize = 10;

/// Maximum channel count supported directly by inline biquad filter state.
pub const MAX_DSP_CHANNELS: usize = 8;

/// Standard ISO 10-band center frequencies in Hz (`f32`, 31.25 Hz to 16 kHz).
pub const EQ_BAND_FREQS: [f32; EQ_BAND_COUNT] = [
    31.25, 62.5, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0,
];

/// Ten octave-spaced integer center frequencies matching the app's EQ model.
pub const EQ_BAND_FREQUENCIES_HZ: [u32; EQ_BAND_COUNT] =
    [31, 62, 125, 250, 500, 1000, 2000, 4000, 8000, 16000];

const FILTERS_PER_CHANNEL: usize = EQ_BAND_COUNT + 2; // 10-band EQ + bass + treble

/// Default Q factor for octave-spaced graphic EQ bands (~sqrt(2)).
pub const DEFAULT_EQ_Q: f32 = std::f32::consts::SQRT_2;

/// Minimum/maximum per-band EQ gain in dB.
pub const MIN_EQ_GAIN_DB: f32 = -24.0;
pub const MAX_EQ_GAIN_DB: f32 = 24.0;

/// Minimum/maximum preamp and ReplayGain range in dB.
pub const MIN_PREAMP_DB: f32 = -30.0;
pub const MAX_PREAMP_DB: f32 = 30.0;

/// Maximum positive sample delay supported by the real-time delay line (ms).
pub const DEFAULT_MAX_DELAY_MS: u32 = 1000;

/// Threshold below which a gain in dB is treated as flat (0 dB).
const FLAT_GAIN_EPS_DB: f32 = 1e-4;

/// Denormal flush floor for biquad state variables.
const DENORMAL_FLOOR: f64 = 1e-24;

/// Configuration for a single parametric/graphic EQ band.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EqBandConfig {
    pub freq_hz: f32,
    pub gain_db: f32,
    pub q: f32,
}

impl EqBandConfig {
    pub const fn new(freq_hz: f32, gain_db: f32, q: f32) -> Self {
        Self {
            freq_hz,
            gain_db,
            q,
        }
    }
}

/// Configuration for the soft-knee peak limiter.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LimiterConfig {
    pub enabled: bool,
    /// Level in dBFS where soft-knee compression begins (e.g. -1.5 dBFS).
    pub threshold_db: f32,
    /// Absolute maximum output peak in dBFS (e.g. -0.1 dBFS, clamped <= 0.0).
    pub ceiling_db: f32,
    /// Soft-knee width in dB (0.0 = hard knee, 3.0 = gentle soft knee).
    pub knee_db: f32,
    /// Envelope attack time constant in milliseconds.
    pub attack_ms: f32,
    /// Envelope release time constant in milliseconds.
    pub release_ms: f32,
}

impl Default for LimiterConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            threshold_db: -1.5,
            ceiling_db: -0.1,
            knee_db: 3.0,
            attack_ms: 0.5,
            release_ms: 50.0,
        }
    }
}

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

/// Plain, `Copy` handoff config for the native feeder DSP chain. `nova-audio`
/// never reads settings files; the app converts its validated EQ/processing
/// models into this struct.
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

#[inline]
fn db_to_linear_f64(db: f64) -> f64 {
    10.0_f64.powf(db / 20.0)
}

#[inline]
fn linear_to_db_f64(lin: f64) -> f64 {
    20.0 * lin.max(1e-12).log10()
}

#[inline]
fn sanitize_f32(v: f32, fallback: f32) -> f32 {
    if v.is_finite() {
        v
    } else {
        fallback
    }
}

#[inline]
fn store_f32(atom: &AtomicU32, v: f32) {
    atom.store(v.to_bits(), Ordering::Relaxed);
}

#[inline]
fn load_f32(atom: &AtomicU32) -> f32 {
    f32::from_bits(atom.load(Ordering::Relaxed))
}

struct AtomicEqBand {
    freq_hz: AtomicU32,
    gain_db: AtomicU32,
    q: AtomicU32,
}

impl AtomicEqBand {
    fn new(freq_hz: f32, gain_db: f32, q: f32) -> Self {
        Self {
            freq_hz: AtomicU32::new(freq_hz.to_bits()),
            gain_db: AtomicU32::new(gain_db.to_bits()),
            q: AtomicU32::new(q.to_bits()),
        }
    }
}

/// Thread-safe, lock-free parameter bank for the real-time DSP chain.
///
/// Control/UI threads mutate parameters via atomics; the audio render thread
/// checks `generation()` and snapshots changed values with zero locks and zero
/// heap allocations.
pub struct DspControls {
    generation: AtomicU64,
    bypass_all: AtomicBool,

    // 10-band EQ
    eq_enabled: AtomicBool,
    eq_bands: [AtomicEqBand; EQ_BAND_COUNT],

    // ReplayGain / Loudness Preamp
    preamp_db: AtomicU32,
    replay_gain_db: AtomicU32,
    replay_gain_peak: AtomicU32,

    // Soft-knee peak limiter
    limiter_enabled: AtomicBool,
    limiter_threshold_db: AtomicU32,
    limiter_ceiling_db: AtomicU32,
    limiter_knee_db: AtomicU32,
    limiter_attack_ms: AtomicU32,
    limiter_release_ms: AtomicU32,

    // A/V audio delay offset (ms; positive delays audio samples in DSP,
    // negative is preserved as metadata for video clock sync).
    delay_ms: AtomicU32,
}

impl DspControls {
    /// Construct flat, unity-gain DSP controls with the soft-knee peak limiter
    /// armed and 0 ms delay.
    pub fn new() -> Self {
        let defaults = LimiterConfig::default();
        let eq_bands =
            std::array::from_fn(|i| AtomicEqBand::new(EQ_BAND_FREQS[i], 0.0, DEFAULT_EQ_Q));
        Self {
            generation: AtomicU64::new(1),
            bypass_all: AtomicBool::new(false),
            eq_enabled: AtomicBool::new(true),
            eq_bands,
            preamp_db: AtomicU32::new(0.0f32.to_bits()),
            replay_gain_db: AtomicU32::new(0.0f32.to_bits()),
            replay_gain_peak: AtomicU32::new(0.0f32.to_bits()),
            limiter_enabled: AtomicBool::new(defaults.enabled),
            limiter_threshold_db: AtomicU32::new(defaults.threshold_db.to_bits()),
            limiter_ceiling_db: AtomicU32::new(defaults.ceiling_db.to_bits()),
            limiter_knee_db: AtomicU32::new(defaults.knee_db.to_bits()),
            limiter_attack_ms: AtomicU32::new(defaults.attack_ms.to_bits()),
            limiter_release_ms: AtomicU32::new(defaults.release_ms.to_bits()),
            delay_ms: AtomicU32::new(0.0f32.to_bits()),
        }
    }

    pub fn new_arc() -> Arc<Self> {
        Arc::new(Self::new())
    }

    #[inline]
    fn bump_generation(&self) {
        self.generation.fetch_add(1, Ordering::Release);
    }

    #[inline]
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Master bypass for the entire DSP chain (bit-exact passthrough).
    pub fn set_bypass(&self, bypass: bool) {
        self.bypass_all.store(bypass, Ordering::Relaxed);
        self.bump_generation();
    }

    pub fn is_bypassed(&self) -> bool {
        self.bypass_all.load(Ordering::Relaxed)
    }

    /// Enable or disable the 10-band EQ stage.
    pub fn set_eq_enabled(&self, enabled: bool) {
        self.eq_enabled.store(enabled, Ordering::Relaxed);
        self.bump_generation();
    }

    pub fn is_eq_enabled(&self) -> bool {
        self.eq_enabled.load(Ordering::Relaxed)
    }

    /// Set a graphic EQ band's gain in dB (`band` in `0..10`, clamped to `[-24, +24]` dB).
    pub fn set_eq_band_gain_db(&self, band: usize, gain_db: f32) {
        if band >= EQ_BAND_COUNT {
            return;
        }
        let g = sanitize_f32(gain_db, 0.0).clamp(MIN_EQ_GAIN_DB, MAX_EQ_GAIN_DB);
        store_f32(&self.eq_bands[band].gain_db, g);
        self.bump_generation();
    }

    /// Set all 10 graphic EQ band gains in dB in a single generation update.
    pub fn set_eq_gains_db(&self, gains_db: [f32; EQ_BAND_COUNT]) {
        for (i, &gain_db) in gains_db.iter().enumerate() {
            let g = sanitize_f32(gain_db, 0.0).clamp(MIN_EQ_GAIN_DB, MAX_EQ_GAIN_DB);
            store_f32(&self.eq_bands[i].gain_db, g);
        }
        self.bump_generation();
    }

    /// Configure a parametric EQ band (frequency, gain in dB, and Q).
    pub fn set_eq_band(&self, band: usize, config: EqBandConfig) {
        if band >= EQ_BAND_COUNT {
            return;
        }
        let freq = sanitize_f32(config.freq_hz, EQ_BAND_FREQS[band]).clamp(16.0, 24_000.0);
        let gain = sanitize_f32(config.gain_db, 0.0).clamp(MIN_EQ_GAIN_DB, MAX_EQ_GAIN_DB);
        let q = sanitize_f32(config.q, DEFAULT_EQ_Q).clamp(0.1, 18.0);
        store_f32(&self.eq_bands[band].freq_hz, freq);
        store_f32(&self.eq_bands[band].gain_db, gain);
        store_f32(&self.eq_bands[band].q, q);
        self.bump_generation();
    }

    /// Reset all 10 EQ bands back to flat ISO defaults.
    pub fn reset_eq(&self) {
        for (i, band) in self.eq_bands.iter().enumerate() {
            store_f32(&band.freq_hz, EQ_BAND_FREQS[i]);
            store_f32(&band.gain_db, 0.0);
            store_f32(&band.q, DEFAULT_EQ_Q);
        }
        self.bump_generation();
    }

    pub fn eq_band(&self, band: usize) -> Option<EqBandConfig> {
        self.eq_bands.get(band).map(|b| EqBandConfig {
            freq_hz: load_f32(&b.freq_hz),
            gain_db: load_f32(&b.gain_db),
            q: load_f32(&b.q),
        })
    }

    /// Returns true if the EQ stage is disabled or every band is flat (0 dB).
    pub fn is_eq_flat(&self) -> bool {
        if !self.eq_enabled.load(Ordering::Relaxed) {
            return true;
        }
        self.eq_bands
            .iter()
            .all(|b| load_f32(&b.gain_db).abs() < FLAT_GAIN_EPS_DB)
    }

    /// Set general preamp gain in dB (clamped to `[-30, +30]` dB).
    pub fn set_preamp_db(&self, db: f32) {
        let clamped = sanitize_f32(db, 0.0).clamp(MIN_PREAMP_DB, MAX_PREAMP_DB);
        store_f32(&self.preamp_db, clamped);
        self.bump_generation();
    }

    pub fn preamp_db(&self) -> f32 {
        load_f32(&self.preamp_db)
    }

    /// Set ReplayGain / EBU R128 loudness normalization gain in dB and optional
    /// track peak (`0.0` disables peak-based pre-attenuation; limiter still guards).
    pub fn set_replay_gain(&self, gain_db: f32, peak: f32) {
        let g = sanitize_f32(gain_db, 0.0).clamp(MIN_PREAMP_DB, MAX_PREAMP_DB);
        let p = sanitize_f32(peak, 0.0).clamp(0.0, 4.0);
        store_f32(&self.replay_gain_db, g);
        store_f32(&self.replay_gain_peak, p);
        self.bump_generation();
    }

    pub fn replay_gain_db(&self) -> f32 {
        load_f32(&self.replay_gain_db)
    }

    pub fn replay_gain_peak(&self) -> f32 {
        load_f32(&self.replay_gain_peak)
    }

    /// Configure the soft-knee peak limiter.
    pub fn set_limiter(&self, config: LimiterConfig) {
        let ceiling = sanitize_f32(config.ceiling_db, -0.1).clamp(-24.0, 0.0);
        let threshold = sanitize_f32(config.threshold_db, -1.5).clamp(-36.0, ceiling);
        let knee = sanitize_f32(config.knee_db, 3.0).clamp(0.0, 24.0);
        let attack = sanitize_f32(config.attack_ms, 0.5).clamp(0.05, 50.0);
        let release = sanitize_f32(config.release_ms, 50.0).clamp(5.0, 1000.0);

        self.limiter_enabled
            .store(config.enabled, Ordering::Relaxed);
        store_f32(&self.limiter_threshold_db, threshold);
        store_f32(&self.limiter_ceiling_db, ceiling);
        store_f32(&self.limiter_knee_db, knee);
        store_f32(&self.limiter_attack_ms, attack);
        store_f32(&self.limiter_release_ms, release);
        self.bump_generation();
    }

    pub fn limiter(&self) -> LimiterConfig {
        LimiterConfig {
            enabled: self.limiter_enabled.load(Ordering::Relaxed),
            threshold_db: load_f32(&self.limiter_threshold_db),
            ceiling_db: load_f32(&self.limiter_ceiling_db),
            knee_db: load_f32(&self.limiter_knee_db),
            attack_ms: load_f32(&self.limiter_attack_ms),
            release_ms: load_f32(&self.limiter_release_ms),
        }
    }

    /// Set A/V audio delay offset in milliseconds (`[-2000, +2000]` ms).
    /// Positive values delay audio samples in the real-time delay line;
    /// negative values are reported to the playback clock coordinator.
    pub fn set_delay_ms(&self, delay_ms: f32) {
        let clamped = sanitize_f32(delay_ms, 0.0).clamp(-2000.0, 2000.0);
        store_f32(&self.delay_ms, clamped);
        self.bump_generation();
    }

    pub fn delay_ms(&self) -> f32 {
        load_f32(&self.delay_ms)
    }

    /// True if no active DSP stage modifies samples (fast telemetry check).
    pub fn is_effectively_bypassed(&self) -> bool {
        if self.is_bypassed() {
            return true;
        }
        let preamp_flat = (self.preamp_db() + self.replay_gain_db()).abs() < FLAT_GAIN_EPS_DB
            && self.replay_gain_peak() == 0.0;
        let delay_zero = self.delay_ms() <= 0.0;
        self.is_eq_flat()
            && preamp_flat
            && !self.limiter_enabled.load(Ordering::Relaxed)
            && delay_zero
    }
}

impl Default for DspControls {
    fn default() -> Self {
        Self::new()
    }
}

///Normalized biquad filter coefficients (`a0 = 1.0`) in double precision.
#[derive(Debug, Clone, Copy)]
struct BiquadCoeffs {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    active: bool,
}

impl BiquadCoeffs {
    const IDENTITY: Self = Self {
        b0: 1.0,
        b1: 0.0,
        b2: 0.0,
        a1: 0.0,
        a2: 0.0,
        active: false,
    };

    /// Robert Bristow-Johnson (RBJ) Audio EQ Cookbook peaking EQ filter.
    fn peaking(sample_rate: f64, freq_hz: f64, gain_db: f64, q: f64) -> Self {
        if gain_db.abs() < FLAT_GAIN_EPS_DB as f64 || sample_rate <= 0.0 {
            return Self::IDENTITY;
        }
        let nyquist = sample_rate * 0.5;
        let f0 = freq_hz.clamp(16.0, nyquist * 0.94);
        let q = q.clamp(0.1, 18.0);
        let a = 10.0_f64.powf(gain_db / 40.0);
        let omega = 2.0 * PI * f0 / sample_rate;
        let sin_w = omega.sin();
        let cos_w = omega.cos();
        let alpha = sin_w / (2.0 * q);

        let b0 = 1.0 + alpha * a;
        let b1 = -2.0 * cos_w;
        let b2 = 1.0 - alpha * a;
        let a0 = 1.0 + alpha / a;
        let a1 = -2.0 * cos_w;
        let a2 = 1.0 - alpha / a;

        let inv_a0 = 1.0 / a0;
        Self {
            b0: b0 * inv_a0,
            b1: b1 * inv_a0,
            b2: b2 * inv_a0,
            a1: a1 * inv_a0,
            a2: a2 * inv_a0,
            active: true,
        }
    }
}

/// Transposed Direct Form II biquad state for a single channel.
#[derive(Debug, Clone, Copy, Default)]
struct BiquadState {
    z1: f64,
    z2: f64,
}

impl BiquadState {
    #[inline]
    fn process(&mut self, x: f64, c: &BiquadCoeffs) -> f64 {
        let y = c.b0 * x + self.z1;
        let mut z1 = c.b1 * x - c.a1 * y + self.z2;
        let mut z2 = c.b2 * x - c.a2 * y;
        if z1.abs() < DENORMAL_FLOOR {
            z1 = 0.0;
        }
        if z2.abs() < DENORMAL_FLOOR {
            z2 = 0.0;
        }
        self.z1 = z1;
        self.z2 = z2;
        y
    }

    fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }
}

struct ControlsProcessor {
    controls: Arc<DspControls>,
    sample_rate: u32,
    channels: usize,
    last_generation: u64,

    bypass_all: bool,
    eq_active: bool,
    eq_coeffs: [BiquadCoeffs; EQ_BAND_COUNT],
    eq_states: [[BiquadState; MAX_DSP_CHANNELS]; EQ_BAND_COUNT],

    preamp_linear: f64,
    preamp_active: bool,

    limiter: LimiterConfig,
    limiter_ceiling_lin: f64,
    limiter_attack_coeff: f64,
    limiter_release_coeff: f64,
    limiter_env_gain: f64,

    delay_buf: Vec<f32>,
    delay_max_frames: usize,
    delay_write_frame: usize,
    delay_current_frames: f64,
    delay_target_frames: usize,
}

impl ControlsProcessor {
    fn with_max_delay_ms(
        controls: Arc<DspControls>,
        sample_rate: u32,
        channels: usize,
        max_delay_ms: u32,
    ) -> Self {
        let sr = sample_rate.max(8_000);
        let ch = channels.clamp(1, MAX_DSP_CHANNELS);
        let max_frames = ((sr as u64 * max_delay_ms as u64) / 1000) as usize + 1;
        let ring_frames = max_frames + 1;
        let mut proc = Self {
            controls,
            sample_rate: sr,
            channels: ch,
            last_generation: 0,
            bypass_all: false,
            eq_active: false,
            eq_coeffs: [BiquadCoeffs::IDENTITY; EQ_BAND_COUNT],
            eq_states: [[BiquadState::default(); MAX_DSP_CHANNELS]; EQ_BAND_COUNT],
            preamp_linear: 1.0,
            preamp_active: false,
            limiter: LimiterConfig::default(),
            limiter_ceiling_lin: db_to_linear_f64(-0.1),
            limiter_attack_coeff: 0.0,
            limiter_release_coeff: 0.0,
            limiter_env_gain: 1.0,
            delay_buf: vec![0.0f32; ring_frames * ch],
            delay_max_frames: max_frames,
            delay_write_frame: 0,
            delay_current_frames: 0.0,
            delay_target_frames: 0,
        };
        proc.sync_controls();
        proc
    }

    fn reset(&mut self) {
        for band in &mut self.eq_states {
            for st in band.iter_mut() {
                st.reset();
            }
        }
        self.limiter_env_gain = 1.0;
        self.delay_buf.fill(0.0);
        self.delay_write_frame = 0;
        self.delay_current_frames = self.delay_target_frames as f64;
    }

    #[inline]
    fn sync_controls(&mut self) {
        let gen = self.controls.generation();
        if gen == self.last_generation {
            return;
        }
        self.last_generation = gen;
        self.bypass_all = self.controls.is_bypassed();

        let sr = f64::from(self.sample_rate);
        let eq_enabled = self.controls.is_eq_enabled();
        let mut any_eq = false;
        for i in 0..EQ_BAND_COUNT {
            if eq_enabled {
                let freq = f64::from(load_f32(&self.controls.eq_bands[i].freq_hz));
                let gain = f64::from(load_f32(&self.controls.eq_bands[i].gain_db));
                let q = f64::from(load_f32(&self.controls.eq_bands[i].q));
                let coeffs = BiquadCoeffs::peaking(sr, freq, gain, q);
                any_eq |= coeffs.active;
                self.eq_coeffs[i] = coeffs;
            } else {
                self.eq_coeffs[i] = BiquadCoeffs::IDENTITY;
            }
        }
        if !any_eq && self.eq_active {
            for band in &mut self.eq_states {
                for st in band.iter_mut() {
                    st.reset();
                }
            }
        }
        self.eq_active = any_eq;

        let total_db =
            f64::from(self.controls.preamp_db()) + f64::from(self.controls.replay_gain_db());
        let mut linear = db_to_linear_f64(total_db);
        let rg_peak = f64::from(self.controls.replay_gain_peak());
        if rg_peak > 0.0 && linear * rg_peak > 1.0 {
            linear = 1.0 / rg_peak;
        }
        self.preamp_linear = linear;
        self.preamp_active = (linear - 1.0).abs() > 1e-6;

        let lim = self.controls.limiter();
        self.limiter = lim;
        self.limiter_ceiling_lin = db_to_linear_f64(f64::from(lim.ceiling_db)).min(1.0);
        self.limiter_attack_coeff = (-1.0 / (f64::from(lim.attack_ms) * 0.001 * sr)).exp();
        self.limiter_release_coeff = (-1.0 / (f64::from(lim.release_ms) * 0.001 * sr)).exp();

        let delay_ms = self.controls.delay_ms();
        let target_frames = if delay_ms > 0.0 {
            ((f64::from(delay_ms) * 0.001 * sr).round() as usize).min(self.delay_max_frames)
        } else {
            0
        };
        self.delay_target_frames = target_frames;
    }

    fn process_interleaved(&mut self, data: &mut [f32]) {
        self.sync_controls();
        if self.bypass_all || data.is_empty() {
            return;
        }
        let ch = self.channels;
        if ch == 0 || !data.len().is_multiple_of(ch) {
            return;
        }
        let frames = data.len() / ch;

        if self.eq_active {
            for f in 0..frames {
                let base = f * ch;
                for c in 0..ch {
                    let mut x = f64::from(data[base + c]);
                    for band in 0..EQ_BAND_COUNT {
                        let coeffs = &self.eq_coeffs[band];
                        if coeffs.active {
                            x = self.eq_states[band][c].process(x, coeffs);
                        }
                    }
                    data[base + c] = x as f32;
                }
            }
        }

        if self.preamp_active {
            let g = self.preamp_linear as f32;
            for sample in data.iter_mut() {
                *sample *= g;
            }
        }

        if self.limiter.enabled {
            let threshold_db = f64::from(self.limiter.threshold_db);
            let ceiling_db = f64::from(self.limiter.ceiling_db);
            let knee_db = f64::from(self.limiter.knee_db);
            let half_knee = knee_db * 0.5;
            let ceiling_lin = self.limiter_ceiling_lin;
            let atk = self.limiter_attack_coeff;
            let rel = self.limiter_release_coeff;

            for f in 0..frames {
                let base = f * ch;
                let mut peak = 0.0_f64;
                for c in 0..ch {
                    let a = f64::from(data[base + c]).abs();
                    if a > peak {
                        peak = a;
                    }
                }

                let target_gain = if peak <= 1e-9 {
                    1.0
                } else {
                    let peak_db = linear_to_db_f64(peak);
                    let desired_out_db = if knee_db > 0.0
                        && peak_db > threshold_db - half_knee
                        && peak_db < threshold_db + half_knee
                    {
                        let x = peak_db - (threshold_db - half_knee);
                        peak_db - (x * x) / (2.0 * knee_db)
                    } else if peak_db >= threshold_db + half_knee {
                        let excess = peak_db - threshold_db;
                        let headroom = (ceiling_db - threshold_db).max(0.0);
                        let compressed = if headroom > 1e-4 {
                            threshold_db + headroom * (1.0 - (-excess / headroom).exp())
                        } else {
                            ceiling_db
                        };
                        compressed.min(ceiling_db)
                    } else {
                        peak_db
                    };
                    let desired_out_db = desired_out_db.min(ceiling_db);
                    db_to_linear_f64(desired_out_db - peak_db).min(1.0)
                };

                let coeff = if target_gain < self.limiter_env_gain {
                    atk
                } else {
                    rel
                };
                self.limiter_env_gain = coeff * self.limiter_env_gain + (1.0 - coeff) * target_gain;

                let max_safe_gain = if peak > ceiling_lin {
                    ceiling_lin / peak
                } else {
                    1.0
                };
                let applied_gain = self.limiter_env_gain.min(max_safe_gain);
                if applied_gain < self.limiter_env_gain {
                    self.limiter_env_gain = applied_gain;
                }

                let g = applied_gain as f32;
                let ceil_f32 = ceiling_lin as f32;
                for c in 0..ch {
                    let s = data[base + c] * g;
                    data[base + c] = if s.is_finite() {
                        s.clamp(-ceil_f32, ceil_f32)
                    } else {
                        0.0
                    };
                }
            }
        }

        let target = self.delay_target_frames as f64;
        if self.delay_target_frames > 0 || self.delay_current_frames > 0.5 {
            let ring_frames = self.delay_max_frames + 1;
            let max_step = 0.0625_f64;
            for f in 0..frames {
                let base = f * ch;
                let w = self.delay_write_frame;
                for c in 0..ch {
                    self.delay_buf[w * ch + c] = data[base + c];
                }

                let diff = target - self.delay_current_frames;
                if diff.abs() <= max_step {
                    self.delay_current_frames = target;
                } else {
                    self.delay_current_frames += diff.signum() * max_step;
                }

                let d_floor = self.delay_current_frames.floor() as usize;
                let frac = (self.delay_current_frames - d_floor as f64) as f32;
                let r0 = (w + ring_frames - (d_floor % ring_frames)) % ring_frames;
                let r1 = (w + ring_frames - ((d_floor + 1) % ring_frames)) % ring_frames;

                if frac < 1e-4 {
                    for c in 0..ch {
                        data[base + c] = self.delay_buf[r0 * ch + c];
                    }
                } else {
                    let inv = 1.0 - frac;
                    for c in 0..ch {
                        data[base + c] =
                            self.delay_buf[r0 * ch + c] * inv + self.delay_buf[r1 * ch + c] * frac;
                    }
                }

                self.delay_write_frame = (w + 1) % ring_frames;
            }
        }
    }
}

/// Transposed direct-form II biquad for the feeder DSP chain. Coefficients are
/// normalized by `a0`; `z1`/`z2` are f64 so low bands stay stable at high rates.
#[derive(Debug, Clone, Copy)]
struct FeederBiquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl FeederBiquad {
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

    fn retune_identity(&mut self) {
        self.b0 = 1.0;
        self.b1 = 0.0;
        self.b2 = 0.0;
        self.a1 = 0.0;
        self.a2 = 0.0;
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
        let mut z1 = self.b1 * x - self.a1 * y + self.z2;
        let mut z2 = self.b2 * x - self.a2 * y;
        if z1.abs() < DENORMAL_FLOOR {
            z1 = 0.0;
        }
        if z2.abs() < DENORMAL_FLOOR {
            z2 = 0.0;
        }
        self.z1 = z1;
        self.z2 = z2;
        y as f32
    }
}

fn retune_peaking(f: &mut FeederBiquad, sample_rate: f32, freq: f32, q: f32, gain_db: f32) {
    if sample_rate <= 0.0 || freq <= 0.0 || freq >= sample_rate * 0.49 {
        f.retune_identity();
        return;
    }
    let w0 = 2.0 * PI * freq as f64 / sample_rate as f64;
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
}

/// RBJ shelf with slope S=1.
fn retune_shelf(f: &mut FeederBiquad, sample_rate: f32, freq: f32, gain_db: f32, high: bool) {
    if sample_rate <= 0.0 || freq <= 0.0 || freq >= sample_rate * 0.49 {
        f.retune_identity();
        return;
    }
    let w0 = 2.0 * PI * freq as f64 / sample_rate as f64;
    let a = 10.0_f64.powf(gain_db as f64 / 40.0);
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
}

struct FeederProcessor {
    config: AudioDsp,
    sample_rate: u32,
    channels: usize,
    filters: Vec<FeederBiquad>,
    envelope: f32,
    attack: f32,
    release: f32,
    left_gain: f32,
    right_gain: f32,
    preamp_gain: f32,
}

impl FeederProcessor {
    fn new(config: AudioDsp, sample_rate: u32, channels: usize) -> Self {
        let sample_rate = sample_rate.max(1);
        let channels = channels.max(1);
        let filters = vec![FeederBiquad::identity(); channels * FILTERS_PER_CHANNEL];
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

    fn set_config(&mut self, config: AudioDsp, sample_rate: u32, channels: usize) {
        let sample_rate = sample_rate.max(1);
        let channels = channels.max(1);
        if sample_rate != self.sample_rate || channels != self.channels {
            self.filters
                .resize(channels * FILTERS_PER_CHANNEL, FeederBiquad::identity());
            for filter in &mut self.filters {
                *filter = FeederBiquad::identity();
            }
            self.envelope = 0.0;
            self.sample_rate = sample_rate;
            self.channels = channels;
        }
        let c = sanitize_audio_dsp(config);
        self.config = c;

        for channel in 0..channels {
            let base = channel * FILTERS_PER_CHANNEL;
            for (index, gain) in c.eq_bands_db.into_iter().enumerate() {
                let hz = EQ_BAND_FREQUENCIES_HZ[index] as f32;
                retune_peaking(
                    &mut self.filters[base + index],
                    sample_rate as f32,
                    hz,
                    1.0,
                    gain,
                );
            }
            retune_shelf(
                &mut self.filters[base + EQ_BAND_COUNT],
                sample_rate as f32,
                100.0,
                c.bass_db,
                false,
            );
            retune_shelf(
                &mut self.filters[base + EQ_BAND_COUNT + 1],
                sample_rate as f32,
                5000.0,
                c.treble_db,
                true,
            );
        }

        let balance = c.balance;
        self.left_gain = (1.0 - balance.max(0.0)).clamp(0.0, 1.0);
        self.right_gain = (1.0 + balance.min(0.0)).clamp(0.0, 1.0);
        self.preamp_gain = 10.0_f32.powf((c.preamp_db + c.gain_db) / 20.0).min(64.0);
        let comp = c.compressor;
        self.attack = one_pole(comp.attack_ms, sample_rate as f32);
        self.release = one_pole(comp.release_ms, sample_rate as f32);
    }

    fn reset(&mut self) {
        for filter in &mut self.filters {
            filter.z1 = 0.0;
            filter.z2 = 0.0;
        }
        self.envelope = 0.0;
    }

    fn process(&mut self, samples: &mut [f32]) {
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
                    if channels >= 2 {
                        if channel == 0 {
                            value *= self.left_gain;
                        } else if channel == 1 {
                            value *= self.right_gain;
                        }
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
    let time = (sanitize_f32(time_ms, 10.0) / 1000.0).max(0.000001);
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

fn sanitize_audio_dsp(config: AudioDsp) -> AudioDsp {
    let mut clean = config;
    clean.eq_bands_db = std::array::from_fn(|index| {
        sanitize_f32(config.eq_bands_db[index], 0.0).clamp(-24.0, 24.0)
    });
    clean.preamp_db = sanitize_f32(config.preamp_db, 0.0).clamp(-24.0, 24.0);
    clean.bass_db = sanitize_f32(config.bass_db, 0.0).clamp(-24.0, 24.0);
    clean.treble_db = sanitize_f32(config.treble_db, 0.0).clamp(-24.0, 24.0);
    clean.balance = sanitize_f32(config.balance, 0.0).clamp(-1.0, 1.0);
    clean.gain_db = sanitize_f32(config.gain_db, 0.0).clamp(-60.0, 36.0);
    clean.compressor.threshold_db =
        sanitize_f32(config.compressor.threshold_db, -18.0).clamp(-60.0, 0.0);
    clean.compressor.ratio = sanitize_f32(config.compressor.ratio, 3.0).clamp(1.0, 20.0);
    clean.compressor.knee_db = sanitize_f32(config.compressor.knee_db, 6.0).clamp(0.0, 24.0);
    clean.compressor.makeup_db = sanitize_f32(config.compressor.makeup_db, 0.0).clamp(-24.0, 24.0);
    clean.compressor.attack_ms = sanitize_f32(config.compressor.attack_ms, 10.0).clamp(0.1, 200.0);
    clean.compressor.release_ms =
        sanitize_f32(config.compressor.release_ms, 120.0).clamp(1.0, 2000.0);
    clean
}

/// Initialization input for [`DspProcessor::new`], accepting either a shared
/// lock-free [`DspControls`] bank or a [`AudioDsp`] handoff config.
pub enum DspInit {
    Controls(Arc<DspControls>),
    Config(AudioDsp),
}

impl From<Arc<DspControls>> for DspInit {
    fn from(controls: Arc<DspControls>) -> Self {
        Self::Controls(controls)
    }
}

impl From<AudioDsp> for DspInit {
    fn from(config: AudioDsp) -> Self {
        Self::Config(config)
    }
}

enum DspBackend {
    Controls(Box<ControlsProcessor>),
    Feeder(FeederProcessor),
}

/// Unified stateful audio DSP processor supporting both lock-free callback
/// [`DspControls`] and feeder [`AudioDsp`] chains.
pub struct DspProcessor {
    backend: DspBackend,
}

impl DspProcessor {
    /// Create a processor from either `Arc<DspControls>` or `AudioDsp`.
    pub fn new(init: impl Into<DspInit>, sample_rate: u32, channels: usize) -> Self {
        let backend = match init.into() {
            DspInit::Controls(controls) => {
                DspBackend::Controls(Box::new(ControlsProcessor::with_max_delay_ms(
                    controls,
                    sample_rate,
                    channels,
                    DEFAULT_MAX_DELAY_MS,
                )))
            }
            DspInit::Config(config) => {
                DspBackend::Feeder(FeederProcessor::new(config, sample_rate, channels))
            }
        };
        Self { backend }
    }

    /// Create a lock-free callback processor with a custom maximum A/V delay capacity.
    pub fn with_max_delay_ms(
        controls: Arc<DspControls>,
        sample_rate: u32,
        channels: usize,
        max_delay_ms: u32,
    ) -> Self {
        Self {
            backend: DspBackend::Controls(Box::new(ControlsProcessor::with_max_delay_ms(
                controls,
                sample_rate,
                channels,
                max_delay_ms,
            ))),
        }
    }

    /// Apply a new [`AudioDsp`] config. A rate/layout change resets history;
    /// otherwise only coefficients change, keeping filter delay lines continuous.
    pub fn set_config(&mut self, config: AudioDsp, sample_rate: u32, channels: usize) {
        match &mut self.backend {
            DspBackend::Feeder(proc) => proc.set_config(config, sample_rate, channels),
            DspBackend::Controls(_) => {
                self.backend =
                    DspBackend::Feeder(FeederProcessor::new(config, sample_rate, channels));
            }
        }
    }

    /// Reset all stateful filter memory (biquads, envelopes, delay line).
    pub fn reset(&mut self) {
        match &mut self.backend {
            DspBackend::Controls(proc) => proc.reset(),
            DspBackend::Feeder(proc) => proc.reset(),
        }
    }

    pub fn sample_rate(&self) -> u32 {
        match &self.backend {
            DspBackend::Controls(proc) => proc.sample_rate,
            DspBackend::Feeder(proc) => proc.sample_rate,
        }
    }

    pub fn channels(&self) -> usize {
        match &self.backend {
            DspBackend::Controls(proc) => proc.channels,
            DspBackend::Feeder(proc) => proc.channels,
        }
    }

    /// Current target delay in frames applied by the delay stage (0 for feeder configs).
    pub fn delay_target_frames(&self) -> usize {
        match &self.backend {
            DspBackend::Controls(proc) => proc.delay_target_frames,
            DspBackend::Feeder(_) => 0,
        }
    }

    /// Process an interleaved `f32` audio buffer in-place.
    pub fn process_interleaved(&mut self, data: &mut [f32]) {
        match &mut self.backend {
            DspBackend::Controls(proc) => proc.process_interleaved(data),
            DspBackend::Feeder(proc) => proc.process(data),
        }
    }

    /// Process interleaved frames in-place (trailing partial frames are untouched).
    pub fn process(&mut self, samples: &mut [f32]) {
        match &mut self.backend {
            DspBackend::Feeder(proc) => proc.process(samples),
            DspBackend::Controls(proc) => proc.process_interleaved(samples),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn rms(samples: &[f32]) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        let sum_sq: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        (sum_sq / samples.len() as f64).sqrt()
    }

    fn sine_wave(sample_rate: u32, freq_hz: f64, frames: usize, amp: f32) -> Vec<f32> {
        (0..frames)
            .map(|i| {
                let t = i as f64 / f64::from(sample_rate);
                (t * freq_hz * 2.0 * PI).sin() as f32 * amp
            })
            .collect()
    }

    fn config() -> AudioDsp {
        AudioDsp {
            enabled: true,
            ..AudioDsp::default()
        }
    }

    fn tone(hz: f32, seconds: f32, rate: u32) -> Vec<f32> {
        (0..(seconds * rate as f32) as usize)
            .map(|n| (0.5 * (2.0 * PI * hz as f64 * n as f64 / rate as f64).sin()) as f32)
            .collect()
    }

    fn rms_over(samples: &[f32], start: usize, end: usize) -> f64 {
        let slice = &samples[start..end.min(samples.len())];
        (slice.iter().map(|s| (*s as f64).powi(2)).sum::<f64>() / slice.len() as f64).sqrt()
    }

    #[test]
    fn flat_eq_and_disabled_limiter_are_bit_exact_passthrough() {
        let controls = DspControls::new_arc();
        controls.set_limiter(LimiterConfig {
            enabled: false,
            ..LimiterConfig::default()
        });
        assert!(controls.is_eq_flat());
        assert!(controls.is_effectively_bypassed());

        let mut proc = DspProcessor::new(controls, 48_000, 2);
        let original: Vec<f32> = (0..512).map(|i| ((i as f32) * 0.031).sin() * 0.5).collect();
        let mut buf = original.clone();
        proc.process_interleaved(&mut buf);
        assert_eq!(buf, original, "flat DSP must be bit-exact passthrough");
    }

    #[test]
    fn biquad_eq_boost_and_cut_match_target_frequency_response() {
        let sr = 48_000;
        let controls = DspControls::new_arc();
        controls.set_limiter(LimiterConfig {
            enabled: false,
            ..LimiterConfig::default()
        });
        controls.set_eq_band_gain_db(5, 6.0);
        assert!(!controls.is_eq_flat());

        let mut proc = DspProcessor::new(controls.clone(), sr, 1);
        let mut tone_1k = sine_wave(sr, 1000.0, 4800, 0.2);
        let in_rms = rms(&tone_1k[1000..]);
        proc.process_interleaved(&mut tone_1k);
        let out_rms = rms(&tone_1k[1000..]);
        let gain_db = 20.0 * (out_rms / in_rms).log10();
        assert!(
            (gain_db - 6.0).abs() < 0.35,
            "expected ~+6 dB at 1 kHz, got {gain_db:.2} dB"
        );

        proc.reset();
        let mut tone_62 = sine_wave(sr, 62.5, 9600, 0.2);
        let in_62 = rms(&tone_62[2400..]);
        proc.process_interleaved(&mut tone_62);
        let out_62 = rms(&tone_62[2400..]);
        let gain_62_db = 20.0 * (out_62 / in_62).log10();
        assert!(
            gain_62_db.abs() < 0.5,
            "expected ~0 dB at 62.5 Hz, got {gain_62_db:.2} dB"
        );

        controls.set_eq_band_gain_db(5, -6.0);
        proc.reset();
        let mut tone_cut = sine_wave(sr, 1000.0, 4800, 0.2);
        let in_cut = rms(&tone_cut[1000..]);
        proc.process_interleaved(&mut tone_cut);
        let out_cut = rms(&tone_cut[1000..]);
        let cut_db = 20.0 * (out_cut / in_cut).log10();
        assert!(
            (cut_db + 6.0).abs() < 0.35,
            "expected ~-6 dB at 1 kHz, got {cut_db:.2} dB"
        );
    }

    #[test]
    fn biquad_eq_extreme_settings_remain_stable_and_finite() {
        let controls = DspControls::new_arc();
        controls.set_eq_gains_db([
            24.0, -24.0, 24.0, -24.0, 24.0, -24.0, 24.0, -24.0, 24.0, 24.0,
        ]);
        let mut proc = DspProcessor::new(controls, 44_100, 2);
        let mut impulse = vec![0.0f32; 24_000 * 2];
        impulse[0] = 1.0;
        impulse[1] = -1.0;
        proc.process_interleaved(&mut impulse);
        assert!(
            impulse.iter().all(|s| s.is_finite() && s.abs() <= 1.0),
            "EQ + limiter must stay finite and bounded"
        );
        let tail_peak = impulse[20_000 * 2..]
            .iter()
            .fold(0.0f32, |m, &v| m.max(v.abs()));
        assert!(tail_peak < 1e-4, "impulse tail did not decay: {tail_peak}");
    }

    #[test]
    fn parametric_eq_custom_frequency_and_q_override_works() {
        let sr = 48_000;
        let controls = DspControls::new_arc();
        controls.set_limiter(LimiterConfig {
            enabled: false,
            ..LimiterConfig::default()
        });
        controls.set_eq_band(0, EqBandConfig::new(750.0, 9.0, 4.0));
        assert_eq!(
            controls.eq_band(0),
            Some(EqBandConfig::new(750.0, 9.0, 4.0))
        );

        let mut proc = DspProcessor::new(controls, sr, 1);
        let mut tone = sine_wave(sr, 750.0, 4800, 0.15);
        let in_rms = rms(&tone[1200..]);
        proc.process_interleaved(&mut tone);
        let out_rms = rms(&tone[1200..]);
        let gain_db = 20.0 * (out_rms / in_rms).log10();
        assert!(
            (gain_db - 9.0).abs() < 0.4,
            "expected ~+9 dB at parametric 750 Hz, got {gain_db:.2} dB"
        );
    }

    #[test]
    fn av_delay_slew_transitions_smoothly_when_changed_live() {
        let sr = 48_000;
        let controls = DspControls::new_arc();
        controls.set_limiter(LimiterConfig {
            enabled: false,
            ..LimiterConfig::default()
        });
        let mut proc = DspProcessor::new(controls.clone(), sr, 2);

        let mut chunk1 = vec![0.5f32; 256 * 2];
        proc.process_interleaved(&mut chunk1);
        assert_eq!(chunk1, vec![0.5f32; 256 * 2]);

        controls.set_delay_ms(5.0);
        let mut chunk2 = vec![0.5f32; 512 * 2];
        proc.process_interleaved(&mut chunk2);
        assert_eq!(proc.delay_target_frames(), 240);
        assert!(chunk2.iter().all(|s| s.is_finite() && s.abs() <= 0.51));
    }

    #[test]
    fn soft_knee_limiter_prevents_clipping_under_heavy_boost() {
        let controls = DspControls::new_arc();
        controls.set_preamp_db(12.0);
        controls.set_replay_gain(6.0, 0.0);
        controls.set_eq_band_gain_db(2, 9.0);
        let ceiling_db = -0.2f32;
        controls.set_limiter(LimiterConfig {
            enabled: true,
            threshold_db: -2.0,
            ceiling_db,
            knee_db: 3.0,
            attack_ms: 0.3,
            release_ms: 40.0,
        });

        let mut proc = DspProcessor::new(controls, 48_000, 2);
        let mono = sine_wave(48_000, 125.0, 4800, 0.8);
        let mut stereo = Vec::with_capacity(mono.len() * 2);
        for &s in &mono {
            stereo.push(s);
            stereo.push(s * 0.5);
        }

        proc.process_interleaved(&mut stereo);
        let max_allowed = db_to_linear_f64(f64::from(ceiling_db)) as f32 + 1e-5;
        let peak = stereo.iter().fold(0.0f32, |m, &v| m.max(v.abs()));
        assert!(
            peak <= max_allowed,
            "limiter failed to contain peak: {peak} > {max_allowed}"
        );
        let mut checked = 0usize;
        for pair in stereo[1000..].as_chunks::<2>().0 {
            if pair[0].abs() > 0.1 {
                let ratio = pair[0] / pair[1];
                assert!(
                    (ratio - 2.0).abs() < 0.05,
                    "channel-linked limiter altered stereo balance: ratio={ratio}"
                );
                checked += 1;
            }
        }
        assert!(checked > 100);
    }

    #[test]
    fn replay_gain_peak_headroom_prevents_preamp_clipping() {
        let controls = DspControls::new_arc();
        controls.set_limiter(LimiterConfig {
            enabled: false,
            ..LimiterConfig::default()
        });
        controls.set_replay_gain(6.0, 0.8);
        let mut proc = DspProcessor::new(controls, 48_000, 1);
        let mut buf = vec![0.8f32; 64];
        proc.process_interleaved(&mut buf);
        for &s in &buf {
            assert!((s - 1.0).abs() < 1e-4, "expected peak-guarded 1.0, got {s}");
        }
    }

    #[test]
    fn av_delay_offset_shifts_impulse_by_exact_frames() {
        let sr = 48_000;
        let controls = DspControls::new_arc();
        controls.set_limiter(LimiterConfig {
            enabled: false,
            ..LimiterConfig::default()
        });
        controls.set_delay_ms(10.0);
        let mut proc = DspProcessor::new(controls, sr, 2);
        proc.reset();
        assert_eq!(proc.delay_target_frames(), 480);

        let mut buf = vec![0.0f32; 1024 * 2];
        buf[0] = 0.75;
        buf[1] = -0.5;
        proc.process_interleaved(&mut buf);

        for f in 0..480 {
            assert_eq!(
                buf[f * 2],
                0.0,
                "unexpected signal before delay at frame {f}"
            );
            assert_eq!(buf[f * 2 + 1], 0.0);
        }
        assert!((buf[480 * 2] - 0.75).abs() < 1e-6);
        assert!((buf[480 * 2 + 1] + 0.5).abs() < 1e-6);
    }

    #[test]
    fn master_bypass_skips_all_stages() {
        let controls = DspControls::new_arc();
        controls.set_preamp_db(12.0);
        controls.set_eq_band_gain_db(4, 12.0);
        controls.set_delay_ms(50.0);
        controls.set_bypass(true);

        let mut proc = DspProcessor::new(controls, 48_000, 2);
        let original = vec![0.25f32, -0.4, 0.1, 0.8];
        let mut buf = original.clone();
        proc.process_interleaved(&mut buf);
        assert_eq!(buf, original);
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
        for sample in stereo.as_chunks_mut::<2>().0 {
            sample[0] = 0.5;
        }
        let mut cfg = config();
        cfg.balance = -1.0;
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
        cfg.gain_db = 24.0;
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
    fn low_sample_rate_nyquist_bands_and_live_retune_stay_stable() {
        let mut cfg = config();
        cfg.eq_bands_db = [12.0; EQ_BAND_COUNT];
        cfg.bass_db = 6.0;
        cfg.treble_db = 12.0;
        cfg.limiter = true;
        for rate in [8_000u32, 16_000, 22_050, 32_000] {
            let mut proc = DspProcessor::new(cfg, rate, 1);
            let mut samples = tone(440.0, 0.5, rate);
            proc.process(&mut samples);
            assert!(
                samples.iter().all(|s| s.is_finite() && s.abs() <= 1.0),
                "unstable IIR output at {rate} Hz"
            );
        }

        // Verify live set_config preserves biquad delay lines instead of zeroing z1/z2.
        let mut proc = DspProcessor::new(cfg, 48_000, 1);
        let mut block = tone(1000.0, 0.05, 48_000);
        proc.process(&mut block);
        cfg.eq_bands_db[5] = 6.0;
        proc.set_config(cfg, 48_000, 1);
        if let DspBackend::Feeder(ref inner) = proc.backend {
            assert!(
                inner.filters.iter().any(|f| f.z1 != 0.0 || f.z2 != 0.0),
                "live set_config cleared biquad delay lines"
            );
        }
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

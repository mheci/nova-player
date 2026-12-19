use crate::buffer::RingBuffer;
use crate::dsp::{DspControls, DspProcessor};
use crate::error::AudioError;
use crate::telemetry::{
    AtomicAudioClock, AudioClockSample, AudioConfig, AudioOutputMode, AudioSampleFormat,
    AudioTelemetry,
};
use crate::volume::Volume;
use crate::wasapi::resolve_mode_sequence;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufferPolicy {
    /// Total ring capacity in milliseconds (default 300 ms).
    pub capacity_ms: u32,
    /// Prefill target in milliseconds (default 120 ms).
    pub prefill_ms: u32,
}

impl BufferPolicy {
    /// Space that must remain after prefill, so a full prefill cannot turn the
    /// first live push into an immediate overflow.
    pub const MARGIN_MS: u32 = 20;

    pub fn validate(&self) -> Result<(), AudioError> {
        if self.capacity_ms == 0 || self.prefill_ms == 0 {
            return Err(AudioError::InvalidConfig(
                "capacity_ms and prefill_ms must be > 0".into(),
            ));
        }
        if self.prefill_ms > self.capacity_ms.saturating_sub(Self::MARGIN_MS) {
            return Err(AudioError::InvalidConfig(format!(
                "prefill {} ms exceeds capacity {} ms minus {} ms margin",
                self.prefill_ms,
                self.capacity_ms,
                Self::MARGIN_MS
            )));
        }
        Ok(())
    }

    pub fn capacity_samples(&self, sample_rate: u32, channels: usize) -> usize {
        (sample_rate as usize * channels * self.capacity_ms as usize / 1000).max(channels * 4)
    }

    pub fn prefill_samples(&self, sample_rate: u32, channels: usize) -> usize {
        sample_rate as usize * channels * self.prefill_ms as usize / 1000
    }
}

impl Default for BufferPolicy {
    fn default() -> Self {
        Self {
            capacity_ms: 300,
            prefill_ms: 120,
        }
    }
}

enum OutputBackend {
    Cpal(Option<cpal::Stream>),
    #[cfg(windows)]
    Wasapi(crate::wasapi::WasapiStream),
}

pub struct DeviceOutput {
    pub device_name: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub buffer_policy: BufferPolicy,
    ring: Arc<RingBuffer>,
    volume: Volume,
    dsp: Arc<DspControls>,
    clock: Arc<AtomicAudioClock>,
    config: AudioConfig,
    active_mode: AudioOutputMode,
    exclusive_fallback: bool,
    sample_format: AudioSampleFormat,
    buffer_latency_ms: f64,
    backend: Box<OutputBackend>,
    /// Prefill was reached at least once; the stream may be paused now.
    started: bool,
    playing: bool,
    lost: Arc<AtomicBool>,
    error: Arc<Mutex<Option<String>>>,
}

pub struct HeadlessOutput {
    pub sample_rate: u32,
    pub channels: u16,
    pub buffer_policy: BufferPolicy,
    ring: Arc<RingBuffer>,
    volume: Volume,
    dsp: Arc<DspControls>,
    clock: Arc<AtomicAudioClock>,
    requested_mode: AudioOutputMode,
    playing: bool,
}

pub enum AudioOutput {
    Device(DeviceOutput),
    Headless(HeadlessOutput),
}

impl AudioOutput {
    pub fn open() -> Result<Self, AudioError> {
        Self::open_with_policy(BufferPolicy::default())
    }

    pub fn open_headless() -> Self {
        Self::open_headless_with_policy(BufferPolicy::default())
    }

    pub fn open_headless_with_policy(policy: BufferPolicy) -> Self {
        AudioOutput::Headless(HeadlessOutput::with_policy(policy))
    }

    pub fn open_device() -> Result<Self, AudioError> {
        DeviceOutput::open_with_policy(BufferPolicy::default()).map(AudioOutput::Device)
    }

    pub fn open_with_policy(policy: BufferPolicy) -> Result<Self, AudioError> {
        let mut config = AudioConfig::with_policy(policy);
        if let Ok(mode_str) = std::env::var("NOVA_AUDIO_MODE") {
            if let Some(mode) = AudioOutputMode::from_env_str(&mode_str) {
                config.mode = mode;
            }
        }
        Self::open_with_config(config)
    }

    /// Open an audio output with explicit backend mode, preferred format, and
    /// buffer policy. Respects `NOVA_MUTE=1` headless mode before touching any
    /// audio device.
    pub fn open_with_config(config: AudioConfig) -> Result<Self, AudioError> {
        config.buffer_policy.validate()?;
        // Integration tests use this to prove the caller's no-device fallback
        // without unplugging hardware. Debug builds only.
        #[cfg(debug_assertions)]
        if std::env::var_os("NOVA_TEST_NO_AUDIO_DEVICE").is_some() {
            return Err(AudioError::NoDevice);
        }
        if std::env::var("NOVA_MUTE").as_deref() == Ok("1") {
            let mut h = HeadlessOutput::with_policy(config.buffer_policy);
            h.requested_mode = config.mode;
            return Ok(AudioOutput::Headless(h));
        }
        DeviceOutput::open_with_config(config).map(AudioOutput::Device)
    }

    pub fn ring(&self) -> Arc<RingBuffer> {
        match self {
            AudioOutput::Device(d) => d.ring.clone(),
            AudioOutput::Headless(h) => h.ring.clone(),
        }
    }

    /// Access the shared lock-free real-time DSP parameter bank (10-band EQ,
    /// ReplayGain/preamp, soft-knee peak limiter, A/V delay offset).
    pub fn dsp(&self) -> Arc<DspControls> {
        match self {
            AudioOutput::Device(d) => d.dsp(),
            AudioOutput::Headless(h) => h.dsp(),
        }
    }

    /// Read the latest coherent hardware audio clock sample (`IAudioClock::GetPosition` + QPC).
    pub fn clock_sample(&self) -> AudioClockSample {
        match self {
            AudioOutput::Device(d) => d.clock_sample(),
            AudioOutput::Headless(h) => h.clock_sample(),
        }
    }

    /// Snapshot live audio engine telemetry (backend, mode, sample format,
    /// buffer latency, underruns, device recoveries, DSP bypass status).
    pub fn telemetry(&self) -> AudioTelemetry {
        match self {
            AudioOutput::Device(d) => d.telemetry(),
            AudioOutput::Headless(h) => h.telemetry(),
        }
    }

    /// Active output backend mode (`WasapiShared`, `WasapiExclusive`, or `CpalFallback`).
    pub fn output_mode(&self) -> AudioOutputMode {
        match self {
            AudioOutput::Device(d) => d.active_mode,
            AudioOutput::Headless(_) => AudioOutputMode::CpalFallback,
        }
    }

    pub fn set_volume(&self, g: f32) {
        match self {
            AudioOutput::Device(d) => d.volume.set_gain(g),
            AudioOutput::Headless(h) => h.volume.set_gain(g),
        }
    }

    pub fn set_mute(&self, m: bool) {
        match self {
            AudioOutput::Device(d) => d.volume.set_mute(m),
            AudioOutput::Headless(h) => h.volume.set_mute(m),
        }
    }

    pub fn volume(&self) -> f32 {
        match self {
            AudioOutput::Device(d) => d.volume.gain(),
            AudioOutput::Headless(h) => h.volume.gain(),
        }
    }

    pub fn is_mute(&self) -> bool {
        match self {
            AudioOutput::Device(d) => d.volume.is_mute(),
            AudioOutput::Headless(h) => h.volume.is_mute(),
        }
    }

    pub fn device_name(&self) -> String {
        match self {
            AudioOutput::Device(d) => d.device_name.clone(),
            AudioOutput::Headless(_) => "headless".to_string(),
        }
    }

    pub fn sample_rate(&self) -> u32 {
        match self {
            AudioOutput::Device(d) => d.sample_rate,
            AudioOutput::Headless(h) => h.sample_rate,
        }
    }

    pub fn channels(&self) -> u16 {
        match self {
            AudioOutput::Device(d) => d.channels,
            AudioOutput::Headless(h) => h.channels,
        }
    }

    pub fn is_headless(&self) -> bool {
        matches!(self, AudioOutput::Headless(_))
    }

    /// Guarded start: the prefill target must already be in the ring, otherwise
    /// a live device callback would drain an empty ring and underrun. `Feeder`
    /// calls this only after prefill; callers cannot start early.
    pub fn start(&mut self) -> Result<(), AudioError> {
        let policy = self.buffer_policy();
        let prefill = policy.prefill_samples(self.sample_rate(), self.channels() as usize);
        if self.ring().available() < prefill {
            return Err(AudioError::NotPrefilled);
        }
        self.play()
    }

    /// Start with whatever the ring holds. At EOF a short source can never
    /// reach the prefill target; the device may report underruns, which is
    /// expected for a clip shorter than the buffer policy.
    pub fn start_partial(&mut self) -> Result<(), AudioError> {
        self.play()
    }

    fn play(&mut self) -> Result<(), AudioError> {
        match self {
            AudioOutput::Device(device) => device.play(),
            AudioOutput::Headless(headless) => {
                headless.playing = true;
                Ok(())
            }
        }
    }

    /// Stop the device callback so queued samples are not audible while paused.
    pub fn pause(&mut self) {
        match self {
            AudioOutput::Device(device) => device.pause(),
            AudioOutput::Headless(headless) => headless.playing = false,
        }
    }

    /// Resume an already started stream, but only once its ring holds the
    /// prefill target. A stream that never started (or was cleared by a seek)
    /// is a no-op: `Feeder` prefills and calls `start()` first.
    pub fn resume(&mut self) -> Result<(), AudioError> {
        match self {
            AudioOutput::Device(device) => {
                let prefill = device
                    .buffer_policy
                    .prefill_samples(device.sample_rate, device.channels as usize);
                if device.started && device.ring.available() >= prefill {
                    device.play()?;
                }
                Ok(())
            }
            AudioOutput::Headless(headless) => {
                headless.playing = true;
                Ok(())
            }
        }
    }

    pub fn is_playing(&self) -> bool {
        match self {
            AudioOutput::Device(device) => device.playing,
            AudioOutput::Headless(headless) => headless.playing,
        }
    }

    pub fn clear_lost(&self) {
        match self {
            AudioOutput::Device(d) => d.clear_lost(),
            AudioOutput::Headless(_) => {}
        }
    }

    pub fn reopen(&mut self) -> Result<(), AudioError> {
        if let AudioOutput::Device(d) = self {
            let config = d.config;
            let dsp = d.dsp.clone();
            let vol_gain = d.volume.gain();
            let vol_mute = d.volume.is_mute();
            let new = DeviceOutput::open_with_config_and_dsp(config, dsp)?;
            new.volume.set_gain(vol_gain);
            new.volume.set_mute(vol_mute);
            *d = new;
        }
        Ok(())
    }

    pub fn buffer_policy(&self) -> BufferPolicy {
        match self {
            AudioOutput::Device(d) => d.buffer_policy,
            AudioOutput::Headless(h) => h.buffer_policy,
        }
    }

    pub fn is_lost(&self) -> bool {
        match self {
            AudioOutput::Device(d) => d.lost.load(Ordering::Relaxed),
            AudioOutput::Headless(_) => false,
        }
    }

    pub fn take_error(&self) -> Option<String> {
        match self {
            AudioOutput::Device(d) => d.error.lock().ok().and_then(|mut g| g.take()),
            AudioOutput::Headless(_) => None,
        }
    }

    pub fn overruns(&self) -> u64 {
        self.ring().overruns()
    }

    pub fn underruns(&self) -> u64 {
        self.ring().underruns()
    }
}

impl DeviceOutput {
    pub fn open() -> Result<Self, AudioError> {
        Self::open_with_policy(BufferPolicy::default())
    }

    pub fn open_with_policy(policy: BufferPolicy) -> Result<Self, AudioError> {
        let mut config = AudioConfig::with_policy(policy);
        if let Ok(mode_str) = std::env::var("NOVA_AUDIO_MODE") {
            if let Some(mode) = AudioOutputMode::from_env_str(&mode_str) {
                config.mode = mode;
            }
        }
        Self::open_with_config(config)
    }

    pub fn open_with_config(config: AudioConfig) -> Result<Self, AudioError> {
        Self::open_with_config_and_dsp(config, DspControls::new_arc())
    }

    fn open_with_config_and_dsp(
        config: AudioConfig,
        dsp: Arc<DspControls>,
    ) -> Result<Self, AudioError> {
        config.buffer_policy.validate()?;
        let sequence = resolve_mode_sequence(config.mode, cfg!(windows));
        let mut last_err: Option<AudioError> = None;

        for &candidate_mode in sequence {
            match candidate_mode {
                #[cfg(windows)]
                AudioOutputMode::WasapiShared | AudioOutputMode::WasapiExclusive => {
                    let mut attempt_cfg = config;
                    attempt_cfg.mode = candidate_mode;
                    match Self::open_wasapi(attempt_cfg, config.mode, dsp.clone()) {
                        Ok(dev) => return Ok(dev),
                        Err(e) => last_err = Some(e),
                    }
                }
                #[cfg(not(windows))]
                AudioOutputMode::WasapiShared | AudioOutputMode::WasapiExclusive => {}
                AudioOutputMode::CpalFallback => match Self::open_cpal(config, dsp.clone()) {
                    Ok(dev) => return Ok(dev),
                    Err(e) => last_err = Some(e),
                },
            }
        }

        Err(last_err.unwrap_or(AudioError::NoDevice))
    }

    #[cfg(windows)]
    fn open_wasapi(
        attempt_config: AudioConfig,
        original_requested_mode: AudioOutputMode,
        dsp: Arc<DspControls>,
    ) -> Result<Self, AudioError> {
        let policy = attempt_config.buffer_policy;
        let volume = Volume::new();
        let clock = Arc::new(AtomicAudioClock::new());
        let lost = Arc::new(AtomicBool::new(false));
        let error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

        let (stream, ring) = crate::wasapi::WasapiStream::open(
            attempt_config,
            move |sr, ch| {
                let cap = policy.capacity_samples(sr, usize::from(ch));
                Arc::new(RingBuffer::with_channels(cap, usize::from(ch)))
            },
            volume.clone(),
            dsp.clone(),
            clock.clone(),
            lost.clone(),
            error.clone(),
        )?;

        let info = stream.info.clone();
        let exclusive_fallback = info.exclusive_fallback
            || (original_requested_mode == AudioOutputMode::WasapiExclusive
                && info.active_mode != AudioOutputMode::WasapiExclusive);

        let mut stored_config = attempt_config;
        stored_config.mode = original_requested_mode;

        Ok(DeviceOutput {
            device_name: info.device_name,
            sample_rate: info.sample_rate,
            channels: info.channels,
            buffer_policy: policy,
            ring,
            volume,
            dsp,
            clock,
            config: stored_config,
            active_mode: info.active_mode,
            exclusive_fallback,
            sample_format: info.sample_format,
            buffer_latency_ms: info.buffer_latency_ms,
            backend: Box::new(OutputBackend::Wasapi(stream)),
            started: false,
            playing: false,
            lost,
            error,
        })
    }

    fn open_cpal(config: AudioConfig, dsp: Arc<DspControls>) -> Result<Self, AudioError> {
        use cpal::traits::{DeviceTrait, HostTrait};
        let policy = config.buffer_policy;
        let host = cpal::default_host();
        let device = host.default_output_device().ok_or(AudioError::NoDevice)?;
        let device_name = device
            .description()
            .map(|d| d.to_string())
            .unwrap_or_else(|_| "unknown".to_string());

        let target_rate = config.preferred_sample_rate.unwrap_or(48_000);
        // Find an F32 output config.
        let mut f32_range = None;
        let mut best_max = 0;
        if let Ok(configs) = device.supported_output_configs() {
            for r in configs {
                if r.sample_format() == cpal::SampleFormat::F32 {
                    if r.min_sample_rate() <= target_rate && target_rate <= r.max_sample_rate() {
                        f32_range = Some(r);
                        break;
                    }
                    if r.max_sample_rate() > best_max {
                        best_max = r.max_sample_rate();
                        f32_range = Some(r);
                    }
                }
            }
        }
        let range = f32_range.ok_or_else(|| AudioError::Format("no F32 output config".into()))?;
        let sample_rate =
            if range.min_sample_rate() <= target_rate && target_rate <= range.max_sample_rate() {
                target_rate
            } else {
                range.max_sample_rate()
            };
        let supported = range.with_sample_rate(sample_rate);
        let stream_config: cpal::StreamConfig = supported.into();
        let sample_rate_u32 = stream_config.sample_rate;
        let channels = stream_config.channels;

        let capacity = policy.capacity_samples(sample_rate_u32, channels as usize);
        let ring = Arc::new(RingBuffer::with_channels(capacity, channels as usize));
        let volume = Volume::new();
        let clock = Arc::new(AtomicAudioClock::new());
        let lost = Arc::new(AtomicBool::new(false));
        let error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

        // Pre-allocate real-time DSP processor BEFORE entering the cpal callback.
        let mut dsp_proc = DspProcessor::new(dsp.clone(), sample_rate_u32, channels as usize);

        let ring_cb = ring.clone();
        let vol_gain = volume.gain_atomic();
        let vol_mute = volume.mute_atomic();
        let clock_cb = clock.clone();
        let lost_cb = lost.clone();
        let err_store = error.clone();
        let ch_usize = usize::from(channels).max(1);
        let sr_u64 = u64::from(sample_rate_u32);
        let mut played_frames_cb = 0u64;

        let stream = device
            .build_output_stream(
                stream_config,
                move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                    ring_cb.pop_into(data);
                    dsp_proc.process_interleaved(data);
                    let gain = if vol_mute.load(Ordering::Relaxed) {
                        0.0f32
                    } else {
                        f32::from_bits(vol_gain.load(Ordering::Relaxed))
                    };
                    if gain != 1.0 {
                        for s in data.iter_mut() {
                            *s *= gain;
                        }
                    }
                    played_frames_cb =
                        played_frames_cb.saturating_add((data.len() / ch_usize) as u64);
                    clock_cb.publish(played_frames_cb, sr_u64, 0);
                },
                move |err| {
                    lost_cb.store(true, Ordering::Relaxed);
                    if let Ok(mut g) = err_store.lock() {
                        *g = Some(err.to_string());
                    }
                },
                None,
            )
            .map_err(|e| AudioError::Device(e.to_string()))?;

        let buffer_latency_ms = f64::from(policy.prefill_ms);
        let exclusive_fallback = config.mode == AudioOutputMode::WasapiExclusive;

        Ok(DeviceOutput {
            device_name,
            sample_rate: sample_rate_u32,
            channels,
            buffer_policy: policy,
            ring,
            volume,
            dsp,
            clock,
            config,
            active_mode: AudioOutputMode::CpalFallback,
            exclusive_fallback,
            sample_format: AudioSampleFormat::F32,
            buffer_latency_ms,
            backend: Box::new(OutputBackend::Cpal(Some(stream))),
            started: false,
            playing: false,
            lost,
            error,
        })
    }

    pub fn dsp(&self) -> Arc<DspControls> {
        self.dsp.clone()
    }

    pub fn clock_sample(&self) -> AudioClockSample {
        self.clock.read()
    }

    pub fn telemetry(&self) -> AudioTelemetry {
        let device_recoveries = match self.backend.as_ref() {
            OutputBackend::Cpal(_) => 0,
            #[cfg(windows)]
            OutputBackend::Wasapi(w) => w.device_recoveries(),
        };
        AudioTelemetry {
            backend_name: self.active_mode.backend_name().to_string(),
            device_name: self.device_name.clone(),
            requested_mode: self.config.mode,
            active_mode: self.active_mode,
            exclusive_fallback: self.exclusive_fallback,
            sample_rate: self.sample_rate,
            channels: self.channels,
            sample_format: self.sample_format,
            bit_depth: self.sample_format.bit_depth(),
            buffer_latency_ms: self.buffer_latency_ms,
            underrun_count: self.ring.underruns(),
            overrun_count: self.ring.overruns(),
            device_recoveries,
            dsp_bypassed: self.dsp.is_effectively_bypassed(),
        }
    }
}

impl Default for HeadlessOutput {
    fn default() -> Self {
        Self::new()
    }
}

impl HeadlessOutput {
    pub fn new() -> Self {
        Self::with_policy(BufferPolicy::default())
    }

    pub fn with_policy(policy: BufferPolicy) -> Self {
        let sample_rate = 48000;
        let channels = 2u16;
        Self {
            sample_rate,
            channels,
            buffer_policy: policy,
            ring: Arc::new(RingBuffer::with_channels(
                policy.capacity_samples(sample_rate, channels as usize),
                channels as usize,
            )),
            volume: Volume::new(),
            dsp: DspControls::new_arc(),
            clock: Arc::new(AtomicAudioClock::new()),
            requested_mode: AudioOutputMode::CpalFallback,
            playing: false,
        }
    }

    pub fn dsp(&self) -> Arc<DspControls> {
        self.dsp.clone()
    }

    pub fn clock_sample(&self) -> AudioClockSample {
        self.clock.read()
    }

    pub fn telemetry(&self) -> AudioTelemetry {
        AudioTelemetry {
            backend_name: "headless".to_string(),
            device_name: "headless".to_string(),
            requested_mode: self.requested_mode,
            active_mode: AudioOutputMode::CpalFallback,
            exclusive_fallback: false,
            sample_rate: self.sample_rate,
            channels: self.channels,
            sample_format: AudioSampleFormat::F32,
            bit_depth: AudioSampleFormat::F32.bit_depth(),
            buffer_latency_ms: 0.0,
            underrun_count: self.ring.underruns(),
            overrun_count: self.ring.overruns(),
            device_recoveries: 0,
            dsp_bypassed: self.dsp.is_effectively_bypassed(),
        }
    }
}

impl DeviceOutput {
    /// Start (or restart after pause) the device callback.
    pub fn play(&mut self) -> Result<(), AudioError> {
        use cpal::traits::StreamTrait;
        if self.playing {
            return Ok(());
        }
        match self.backend.as_ref() {
            OutputBackend::Cpal(Some(stream)) => {
                stream
                    .play()
                    .map_err(|e| AudioError::Device(e.to_string()))?;
            }
            OutputBackend::Cpal(None) => {}
            #[cfg(windows)]
            OutputBackend::Wasapi(stream) => {
                stream.play()?;
            }
        }
        self.started = true;
        self.playing = true;
        Ok(())
    }

    pub fn pause(&mut self) {
        use cpal::traits::StreamTrait;
        if self.playing {
            match self.backend.as_ref() {
                OutputBackend::Cpal(Some(stream)) => {
                    let _ = stream.pause();
                }
                OutputBackend::Cpal(None) => {}
                #[cfg(windows)]
                OutputBackend::Wasapi(stream) => {
                    stream.pause();
                }
            }
            self.playing = false;
        }
    }

    pub fn clear_lost(&self) {
        self.lost.store(false, Ordering::Relaxed);
        if let Ok(mut g) = self.error.lock() {
            *g = None;
        }
    }
}

impl Drop for DeviceOutput {
    fn drop(&mut self) {
        // Dropping backend stops playback and joins any render thread cleanly.
        match self.backend.as_mut() {
            OutputBackend::Cpal(stream) => {
                stream.take();
            }
            #[cfg(windows)]
            OutputBackend::Wasapi(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::LimiterConfig;

    #[test]
    fn headless_constructs() {
        let out = AudioOutput::open_headless();
        assert!(out.is_headless());
        assert_eq!(out.device_name(), "headless");
        assert_eq!(out.sample_rate(), 48000);
        assert_eq!(out.channels(), 2);
    }

    #[test]
    fn mute_toggle() {
        let out = AudioOutput::open_headless();
        out.set_mute(true);
        assert!(out.is_mute());
        out.set_mute(false);
        assert!(!out.is_mute());
    }

    #[test]
    fn no_device_error_display() {
        let e = AudioError::NoDevice;
        assert!(e.to_string().contains("no output"));
    }

    #[test]
    fn start_before_prefill_is_rejected() {
        let mut out = AudioOutput::open_headless();
        assert_eq!(out.start(), Err(AudioError::NotPrefilled));
        let prefill = BufferPolicy::default().prefill_samples(out.sample_rate(), 2);
        out.ring().push(&vec![0.0f32; prefill]);
        assert!(out.start().is_ok());
    }

    #[test]
    fn policy_validation_rejects_prefill_overflow() {
        assert!(BufferPolicy::default().validate().is_ok());
        // 960-sample ring at 48 kHz stereo is 10 ms; 11,520 samples is 120 ms.
        let bad = BufferPolicy {
            capacity_ms: 10,
            prefill_ms: 120,
        };
        assert!(bad.validate().is_err());
        assert!(AudioOutput::open_with_policy(bad).is_err());
    }

    #[test]
    fn headless_pause_resume_keeps_stream_state() {
        let mut out = AudioOutput::open_headless();
        assert!(!out.is_playing());
        let prefill = BufferPolicy::default().prefill_samples(out.sample_rate(), 2);
        out.ring().push(&vec![0.0f32; prefill]);
        out.start().unwrap();
        assert!(out.is_playing());
        out.pause();
        assert!(!out.is_playing());
        out.resume().unwrap();
        assert!(out.is_playing());
    }

    #[test]
    fn start_partial_allows_short_source() {
        let mut out = AudioOutput::open_headless();
        assert_eq!(out.start(), Err(AudioError::NotPrefilled));
        out.start_partial().unwrap();
        assert!(out.is_playing());
    }

    #[test]
    fn headless_ring_follows_policy() {
        let policy = BufferPolicy {
            capacity_ms: 300,
            prefill_ms: 120,
        };
        let out = AudioOutput::open_headless_with_policy(policy);
        assert_eq!(out.buffer_policy(), policy);
        assert_eq!(out.ring().capacity(), policy.capacity_samples(48000, 2));
    }

    #[test]
    fn headless_telemetry_and_dsp_controls_track_state() {
        let out = AudioOutput::open_headless();
        let t0 = out.telemetry();
        assert_eq!(t0.backend_name, "headless");
        assert_eq!(t0.sample_rate, 48_000);
        assert_eq!(t0.channels, 2);
        assert_eq!(t0.bit_depth, 32);
        assert_eq!(t0.underrun_count, 0);
        assert!(!t0.dsp_bypassed, "default limiter is enabled");

        // Trigger an underrun and disable limiter to verify telemetry updates.
        let mut empty = [0.0f32; 8];
        out.ring().pop_into(&mut empty);
        out.dsp().set_limiter(LimiterConfig {
            enabled: false,
            ..LimiterConfig::default()
        });
        let t1 = out.telemetry();
        assert_eq!(t1.underrun_count, 8);
        assert!(t1.dsp_bypassed);
        assert!(!out.clock_sample().valid);
    }

    #[test]
    fn open_with_config_respects_nova_mute_headless() {
        if std::env::var("NOVA_MUTE").as_deref() == Ok("1") {
            let cfg = AudioConfig::default()
                .with_mode(AudioOutputMode::WasapiExclusive)
                .with_preferred_format(96_000, 2);
            let out = AudioOutput::open_with_config(cfg).expect("headless open should succeed");
            assert!(out.is_headless());
            let t = out.telemetry();
            assert_eq!(t.backend_name, "headless");
            assert_eq!(t.requested_mode, AudioOutputMode::WasapiExclusive);
        }
    }
}

//! Audio output mode selection, high-precision device clock sampling, and
//! real-time telemetry structures.

use crate::output::BufferPolicy;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

/// Desired audio output backend and sharing mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AudioOutputMode {
    /// Windows 11 native event-driven WASAPI Shared mode (`IAudioClient3`
    /// minimum-latency engine period with fallback to `IAudioClient::Initialize`).
    /// On non-Windows platforms this resolves to `CpalFallback`.
    #[default]
    WasapiShared,
    /// Windows 11 native event-driven WASAPI Exclusive mode (bit-exact hardware
    /// output with `IsFormatSupported` format probing and automatic graceful
    /// fallback to `WasapiShared` when rejected or busy).
    /// On non-Windows platforms this resolves to `CpalFallback`.
    WasapiExclusive,
    /// Cross-platform `cpal` audio path (default on Linux/non-Windows, and
    /// explicitly selectable fallback on Windows).
    CpalFallback,
}

impl AudioOutputMode {
    /// Human-readable backend identifier used in telemetry and diagnostics.
    pub fn backend_name(self) -> &'static str {
        match self {
            AudioOutputMode::WasapiShared => "wasapi-shared",
            AudioOutputMode::WasapiExclusive => "wasapi-exclusive",
            AudioOutputMode::CpalFallback => "cpal",
        }
    }

    /// Parse an optional environment override (`NOVA_AUDIO_MODE`).
    pub fn from_env_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "shared" | "wasapi" | "wasapi-shared" | "wasapi_shared" => {
                Some(AudioOutputMode::WasapiShared)
            }
            "exclusive" | "wasapi-exclusive" | "wasapi_exclusive" => {
                Some(AudioOutputMode::WasapiExclusive)
            }
            "cpal" | "fallback" | "cpal-fallback" | "cpal_fallback" => {
                Some(AudioOutputMode::CpalFallback)
            }
            _ => None,
        }
    }
}

impl fmt::Display for AudioOutputMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.backend_name())
    }
}

/// Wire sample format negotiated with the audio endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AudioSampleFormat {
    #[default]
    F32,
    I32,
    I24In32,
    I24,
    I16,
}

impl AudioSampleFormat {
    /// Significant bit depth of this format.
    pub fn bit_depth(self) -> u16 {
        match self {
            AudioSampleFormat::F32 | AudioSampleFormat::I32 => 32,
            AudioSampleFormat::I24In32 | AudioSampleFormat::I24 => 24,
            AudioSampleFormat::I16 => 16,
        }
    }

    /// Container size in bytes per sample.
    pub fn container_bytes(self) -> usize {
        match self {
            AudioSampleFormat::F32 | AudioSampleFormat::I32 | AudioSampleFormat::I24In32 => 4,
            AudioSampleFormat::I24 => 3,
            AudioSampleFormat::I16 => 2,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            AudioSampleFormat::F32 => "f32",
            AudioSampleFormat::I32 => "s32",
            AudioSampleFormat::I24In32 => "s24le-in-32",
            AudioSampleFormat::I24 => "s24le",
            AudioSampleFormat::I16 => "s16le",
        }
    }
}

impl fmt::Display for AudioSampleFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Configuration for opening an `AudioOutput` / `DeviceOutput`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioConfig {
    pub mode: AudioOutputMode,
    pub buffer_policy: BufferPolicy,
    /// Preferred sample rate in Hz (used when probing WASAPI Exclusive formats).
    pub preferred_sample_rate: Option<u32>,
    /// Preferred channel count (used when probing WASAPI Exclusive formats).
    pub preferred_channels: Option<u16>,
    /// Automatically recover the WASAPI stream on `AUDCLNT_E_DEVICE_INVALIDATED`
    /// or Windows default render endpoint change (`IMMNotificationClient`).
    pub auto_recover_device: bool,
}

impl Default for AudioConfig {
    fn default() -> Self {
        #[cfg(windows)]
        let default_mode = AudioOutputMode::WasapiShared;
        #[cfg(not(windows))]
        let default_mode = AudioOutputMode::CpalFallback;

        Self {
            mode: default_mode,
            buffer_policy: BufferPolicy::default(),
            preferred_sample_rate: None,
            preferred_channels: None,
            auto_recover_device: true,
        }
    }
}

impl AudioConfig {
    pub fn with_policy(policy: BufferPolicy) -> Self {
        Self {
            buffer_policy: policy,
            ..Self::default()
        }
    }

    pub fn with_mode(mut self, mode: AudioOutputMode) -> Self {
        self.mode = mode;
        self
    }

    pub fn with_preferred_format(mut self, sample_rate: u32, channels: u16) -> Self {
        self.preferred_sample_rate = Some(sample_rate);
        self.preferred_channels = Some(channels);
        self
    }

    pub fn with_auto_recover(mut self, enabled: bool) -> Self {
        self.auto_recover_device = enabled;
        self
    }
}

/// High-precision hardware audio clock sample (`IAudioClock::GetPosition` + QPC).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AudioClockSample {
    /// Device stream position in `frequency` ticks.
    pub position: u64,
    /// Clock tick frequency in Hz (`IAudioClock::GetFrequency`).
    pub frequency: u64,
    /// High-resolution QPC timestamp in 100-nanosecond units correlated with `position`.
    pub qpc_position_100ns: u64,
    /// Whether this sample contains a live hardware clock reading.
    pub valid: bool,
}

impl AudioClockSample {
    /// Playback position in seconds derived from `position / frequency`.
    pub fn position_seconds(&self) -> f64 {
        if self.valid && self.frequency > 0 {
            self.position as f64 / self.frequency as f64
        } else {
            0.0
        }
    }

    /// QPC timestamp converted to seconds.
    pub fn qpc_seconds(&self) -> f64 {
        self.qpc_position_100ns as f64 / 10_000_000.0
    }
}

/// Lock-free single-writer/multi-reader seqlock snapshot for `AudioClockSample`.
///
/// The real-time audio render thread calls `publish` without blocking or
/// allocating; UI / sync threads call `read` to obtain a consistent triplet.
pub struct AtomicAudioClock {
    seq: AtomicU64,
    position: AtomicU64,
    frequency: AtomicU64,
    qpc_position_100ns: AtomicU64,
}

impl AtomicAudioClock {
    pub fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            position: AtomicU64::new(0),
            frequency: AtomicU64::new(0),
            qpc_position_100ns: AtomicU64::new(0),
        }
    }

    /// Publish a new hardware clock sample from the render thread (lock-free).
    pub fn publish(&self, position: u64, frequency: u64, qpc_position_100ns: u64) {
        let s = self.seq.load(Ordering::Relaxed);
        // Odd sequence signals a write in progress. The Release fence prevents
        // subsequent Relaxed payload stores from hoisting before the odd store.
        self.seq.store(s.wrapping_add(1), Ordering::Relaxed);
        std::sync::atomic::fence(Ordering::Release);
        self.position.store(position, Ordering::Relaxed);
        self.frequency.store(frequency, Ordering::Relaxed);
        self.qpc_position_100ns
            .store(qpc_position_100ns, Ordering::Relaxed);
        // Even sequence with Release ordering publishes the coherent triplet.
        self.seq.store(s.wrapping_add(2), Ordering::Release);
    }

    /// Reset clock state (e.g. after device loss or stream reset).
    pub fn clear(&self) {
        self.publish(0, 0, 0);
    }

    /// Read a coherent `AudioClockSample` without locks.
    pub fn read(&self) -> AudioClockSample {
        for _ in 0..8 {
            let s1 = self.seq.load(Ordering::Acquire);
            if s1 & 1 == 1 {
                std::hint::spin_loop();
                continue;
            }
            let position = self.position.load(Ordering::Relaxed);
            let frequency = self.frequency.load(Ordering::Relaxed);
            let qpc_position_100ns = self.qpc_position_100ns.load(Ordering::Relaxed);
            // Acquire fence prevents the Relaxed payload loads above from
            // sinking past the closing sequence check `s2`.
            std::sync::atomic::fence(Ordering::Acquire);
            let s2 = self.seq.load(Ordering::Acquire);
            if s1 == s2 {
                return AudioClockSample {
                    position,
                    frequency,
                    qpc_position_100ns,
                    valid: frequency > 0,
                };
            }
        }
        AudioClockSample::default()
    }
}

impl Default for AtomicAudioClock {
    fn default() -> Self {
        Self::new()
    }
}

/// Snapshot of live audio engine telemetry for HUD / diagnostics.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioTelemetry {
    /// Active backend name (`"wasapi-shared"`, `"wasapi-exclusive"`, `"cpal"`, `"headless"`).
    pub backend_name: String,
    /// Human-readable audio endpoint name.
    pub device_name: String,
    /// Mode requested by the caller.
    pub requested_mode: AudioOutputMode,
    /// Mode currently active on the stream.
    pub active_mode: AudioOutputMode,
    /// True if `WasapiExclusive` was requested and gracefully fell back to `WasapiShared`.
    pub exclusive_fallback: bool,
    /// Negotiated output sample rate in Hz.
    pub sample_rate: u32,
    /// Negotiated output channel count.
    pub channels: u16,
    /// Negotiated hardware wire format.
    pub sample_format: AudioSampleFormat,
    /// Significant bit depth of `sample_format`.
    pub bit_depth: u16,
    /// Hardware device buffer latency in milliseconds.
    pub buffer_latency_ms: f64,
    /// Total sample underruns observed in the ring buffer.
    pub underrun_count: u64,
    /// Total sample overruns observed in the ring buffer.
    pub overrun_count: u64,
    /// Number of successful automatic device-loss / default-endpoint recoveries.
    pub device_recoveries: u64,
    /// Whether the real-time DSP chain is currently in zero-cost bypass.
    pub dsp_bypassed: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_seqlock_roundtrip_and_seconds() {
        let clock = AtomicAudioClock::new();
        assert!(!clock.read().valid);
        assert_eq!(clock.read().position_seconds(), 0.0);

        clock.publish(96_000, 48_000, 20_000_000);
        let sample = clock.read();
        assert!(sample.valid);
        assert_eq!(sample.position, 96_000);
        assert_eq!(sample.frequency, 48_000);
        assert!((sample.position_seconds() - 2.0).abs() < 1e-9);
        assert!((sample.qpc_seconds() - 2.0).abs() < 1e-9);

        clock.clear();
        assert!(!clock.read().valid);
    }

    #[test]
    fn mode_env_parsing_and_display() {
        assert_eq!(
            AudioOutputMode::from_env_str("shared"),
            Some(AudioOutputMode::WasapiShared)
        );
        assert_eq!(
            AudioOutputMode::from_env_str("WASAPI-EXCLUSIVE"),
            Some(AudioOutputMode::WasapiExclusive)
        );
        assert_eq!(
            AudioOutputMode::from_env_str("cpal"),
            Some(AudioOutputMode::CpalFallback)
        );
        assert_eq!(AudioOutputMode::from_env_str("unknown"), None);
        assert_eq!(AudioOutputMode::WasapiShared.to_string(), "wasapi-shared");
        assert_eq!(
            AudioOutputMode::WasapiExclusive.to_string(),
            "wasapi-exclusive"
        );
        assert_eq!(AudioOutputMode::CpalFallback.to_string(), "cpal");
    }

    #[test]
    fn sample_format_bit_depths_and_containers() {
        assert_eq!(AudioSampleFormat::F32.bit_depth(), 32);
        assert_eq!(AudioSampleFormat::F32.container_bytes(), 4);
        assert_eq!(AudioSampleFormat::I32.bit_depth(), 32);
        assert_eq!(AudioSampleFormat::I24In32.bit_depth(), 24);
        assert_eq!(AudioSampleFormat::I24In32.container_bytes(), 4);
        assert_eq!(AudioSampleFormat::I24.bit_depth(), 24);
        assert_eq!(AudioSampleFormat::I24.container_bytes(), 3);
        assert_eq!(AudioSampleFormat::I16.bit_depth(), 16);
        assert_eq!(AudioSampleFormat::I16.container_bytes(), 2);
    }
}

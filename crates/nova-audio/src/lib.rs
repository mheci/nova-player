#![cfg_attr(not(windows), forbid(unsafe_code))]
#![cfg_attr(windows, deny(unsafe_code))]

//! Pure-Rust audio output engine and real-time DSP chain for Nova.
//!
//! Provides:
//! - Bounded lock-free SPSC ring buffer (`RingBuffer`)
//! - Native Windows 11 WASAPI Shared (`IAudioClient3`) and Exclusive output with
//!   MMCSS `"Pro Audio"` thread priority, `IAudioClock` + QPC timing, and
//!   automatic endpoint-change / device-loss recovery (`wasapi`)
//! - Cross-platform `cpal` fallback output and headless (`NOVA_MUTE=1`) path
//! - Real-time & feeder DSP chains (`dsp`): 10-band graphic/parametric biquad EQ,
//!   bass/treble shelves, stereo balance, ReplayGain/loudness preamp,
//!   feed-forward compressor, peak limiter, and A/V audio delay offset
//! - Configurable ITU-R BS.775 5.1/7.1 -> 2.0 downmix (`downmix`), `rubato`
//!   resampling (`resampler`), and atomic volume/mute (`volume`).

pub mod buffer;
pub mod downmix;
pub mod dsp;
pub mod error;
pub mod feeder;
pub mod output;
pub mod resampler;
pub mod telemetry;
pub mod volume;
pub mod wasapi;

pub use buffer::RingBuffer;
pub use downmix::{
    downmix_frame, downmix_frame_with_config, downmix_interleaved, downmix_interleaved_with_config,
    to_output_channels, to_output_channels_with_config, ChannelLayout, DownmixConfig,
};
pub use dsp::{
    AudioDsp, CompressorConfig, DspControls, DspInit, DspProcessor, EqBandConfig, LimiterConfig,
    DEFAULT_EQ_Q, DEFAULT_MAX_DELAY_MS, EQ_BAND_COUNT, EQ_BAND_FREQS, EQ_BAND_FREQUENCIES_HZ,
    MAX_DSP_CHANNELS,
};
pub use error::AudioError;
pub use feeder::{FeedReport, Feeder};
pub use output::{AudioOutput, BufferPolicy, DeviceOutput, HeadlessOutput};
pub use resampler::Resampler;
pub use telemetry::{
    AtomicAudioClock, AudioClockSample, AudioConfig, AudioOutputMode, AudioSampleFormat,
    AudioTelemetry,
};
pub use volume::Volume;

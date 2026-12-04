#![forbid(unsafe_code)]

//! Pure-Rust audio output spike for Nova.
//!
//! Provides a bounded ring buffer, cpal device output, 5.1/7.1 -> stereo downmix,
//! rubato resampling, a native 10-band EQ/compressor/limiter DSP stage, atomic
//! volume/mute, device-loss reporting and a headless (`NOVA_MUTE=1`) path. No
//! decoder is included; callers feed synthetic/PCM data.

pub mod buffer;
pub mod downmix;
pub mod dsp;
pub mod error;
pub mod feeder;
pub mod output;
pub mod resampler;
pub mod volume;

pub use buffer::RingBuffer;
pub use downmix::{downmix_frame, downmix_interleaved, to_output_channels, ChannelLayout};
pub use dsp::{AudioDsp, CompressorConfig, DspProcessor, EQ_BAND_COUNT, EQ_BAND_FREQUENCIES_HZ};
pub use error::AudioError;
pub use feeder::{FeedReport, Feeder};
pub use output::{AudioOutput, BufferPolicy, DeviceOutput, HeadlessOutput};
pub use resampler::Resampler;
pub use volume::Volume;

# nova-audio

Pure-Rust audio output spike for Nova Player.

## API

- `AudioOutput::open()` — opens the default output device, or headless mode when `NOVA_MUTE=1`.
- `AudioOutput::open_headless()` — construct without a device.
- `ring()` — bounded `RingBuffer` (interleaved f32). Producer `push`, device callback `pop_into`.
- `Resampler::new(src_rate, dst_rate, channels, chunk_size)` — rubato FFT resampler.
- `downmix_interleaved` / `downmix_frame` — 5.1/7.1 (and mono) to stereo.
- `Volume` — atomic gain/mute.

## Limits

- No decoder; callers feed PCM.
- Downmix matrices are simplified (documented coefficients); not bit-exact to FFmpeg.
- Device format is F32 only; I16/U16/F64 are rejected at open with `AudioError::Format`.
- Ring buffer is SPSC; single producer/consumer assumed.
- Headless mode has no device and no playback.
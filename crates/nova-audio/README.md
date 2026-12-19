# nova-audio

Pure-Rust audio output spike for Nova Player.

## Native DSP

- `AudioDsp` — `Copy` handoff config: 10-band EQ gains (31..16000 Hz), preamp,
  bass/treble shelves, stereo balance, normalization gain, compressor and a
  peak limiter. NaN/out-of-range values are sanitized at the DSP boundary.
- `DspProcessor::new(config, sample_rate, channels)` / `set_config(...)` /
  `process(&mut interleaved_f32)` / `reset()` — RBJ peaking/shelf biquads with
  per-channel state. Live coefficient changes keep the delay lines, so a
  settings change does not click.
- `Feeder::new_with_dsp(...)` applies the chain to resampled and downmixed
  frames before the ring; `Feeder::set_dsp(...)` updates it while playing.
  This is the native replacement for mpv `--af=equalizer,...` options.

## API

- `AudioOutput::open()` — opens the default output device, or headless mode when `NOVA_MUTE=1`.
- `AudioOutput::open_headless()` / `open_headless_with_policy()` — construct without a device.
- `AudioOutput::ring()` — bounded `RingBuffer` of interleaved f32 samples.
- `Resampler::new(src_rate, dst_rate, channels, chunk_size)` — rubato FFT resampler; `flush()` drains the trailing delay and a partial final chunk.
- `downmix_interleaved` / `downmix_frame` / `to_output_channels` — 5.1/7.1 (and mono) to stereo using the documented matrix.
- `Volume` — atomic gain/mute.
- `Feeder::new(output, src_rate, src_channels, chunk_frames, policy)` + `run(duration, produce)` — real-time paced feeding.

## Buffering policy

- `BufferPolicy { capacity_ms: 300, prefill_ms: 120 }` is the default. The ring holds
  300 ms of output and the producer fills 120 ms before the device starts; 20 ms
  of headroom must remain after prefill (`prefill_ms <= capacity_ms - 20`).
- `BufferPolicy::validate()` rejects zero values and a prefill that would leave
  no room. `Feeder::new()` also checks that the policy's capacity matches the
  output's actual ring, so a bad policy returns `AudioError::InvalidConfig`
  instead of spinning forever in prefill.
- `AudioOutput::start()` is guarded: calling it before the prefill target is in
  the ring returns `AudioError::NotPrefilled`. `Feeder::run()` calls it only
  after prefill.
- `Feeder` paces by the frames `produce()` actually returned, so 0, 512 and
  8192-frame chunks are all handled. It splits pushes to fit free space, waits
  briefly for the device callback, and validates frame alignment of every chunk.
  Surround input is converted with the 5.1/7.1 downmix matrix, not by duplicating
  front-left.

## Ring buffer

- True SPSC: only the producer writes `write`, only the consumer writes `read`.
- Overflow is **drop-newest**: when full, only the frames that fit are written and
  the discarded samples are counted in `overruns()`. There is no drop-oldest
  path, because it would make the producer and consumer both write `read` and
  replay/corrupt samples under concurrent pushes.
- `push` rejects sample counts that are not a multiple of `channels`;
  `pop_into` rejects non-frame-aligned output requests (writes zeros). This
  keeps L/R alignment stable across callbacks.
- Counters: `overruns`, `underruns`, `callbacks`, `requested_samples`,
  `written_samples`, `pushed_samples`, `push_calls`, `min_available`.

## Limits

- No decoder; callers feed PCM.
- Downmix coefficients are simplified (documented); not bit-exact to FFmpeg.
  LFE is excluded (coefficient 0).
- Device format is F32 only; I16/U16/F64 are rejected at open with `AudioError::Format`.
- Headless mode has no device and no playback.

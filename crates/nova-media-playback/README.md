# nova-media-playback

Adapter from `nova-media` decoded output to the `nova-playback` sources. No app,
no FFmpeg/mpv, no display or device-specific code and no new codec dependency.

## API

- `MediaSource::open(path)` opens a `nova_media::MediaFile` and selects the first
  video track and the first *decodable* audio track (`nova-media` skips e.g.
  AC3 when AAC follows, so an unsupported first track cannot cause silence). It decodes up to 64 outputs to find the first audio
  block: MP4/AAC often declares `ch=None`, so `AudioBlock.channels` is
  authoritative for the source and the `Feeder`. A container that declares a
  different count is rejected instead of reinterpreting the interleaved stream;
  when the container omits the rate, the block supplies it too.
- `MediaSource::audio_tracks()` lists audio tracks with language/channels/rate;
  `MediaSource::select_audio_track(id)` switches which one feeds the audio
  source. It drops queued audio from the old track, re-probes channels/rate from
  the new track, and leaves video queues, seek outcome and video generation
  unchanged.
- `MediaSource::audio()` returns a `MediaAudioSource` (`nova_playback::AudioSource`).
  It pulls `AudioBlock`s, passes interleaved f32 through at the source rate and
  channels, and lets the `Feeder`/`to_output_channels` do 5.1/7.1 -> stereo
  downmix and resampling. `set_speed` (0.25x-4x, app policy 0.5x-2x) runs a
  pure-Rust WSOLA stage so pitch is preserved; exactly 1x bypasses the stage and
  is sample-for-sample identical to the direct path.
- `MediaVideoSource::push_until` bounds decoding to the audio-master clock, so a
  speed change moves video frame deadlines and audio tempo together.
- `MediaSource::video()` returns a `MediaVideoSource` (`nova_playback::VideoSource`).
  It maps H.264/HEVC planes, stride/crop, bit depth and PTS to owned 8-bit
  YUV420p `VideoFrame`s in display order, and drops frames before a seek target.
  `next_frame_checked()` reports unsupported 4:2:2/4:4:4, odd dimensions and
  invalid bit depth as `AdapterError`; `MediaSource::stats().dropped_video_frames`
  and `last_error()` expose the same drop without changing the core trait.
- `audio_pending` and `video_pending` are capped (256 blocks / 8 MiB and 16
  frames / 64 MiB). A full queue drops further outputs of that kind, records
  `queue_full`/`dropped_*` and exposes `is_stalled()`/`pending()`. Pausing the
  shared demuxer would starve the other half when its consumer is idle, so the
  other half keeps decoding.
- `MediaVideoSource::push_next` captures `PlaybackCore::video_generation()` at
  decode start and pushes with that token. `push_until(core, max_pts)` bounds
  decoding to the audio-master clock.
- `AudioSource::seek` (also `MediaSource::seek`) calls `MediaFile::seek`, which
  resets decoder state and prunes preroll. The core advances the video
  generation on `Seek` and again on a live `CompleteSeek`; callers must await
  `CompleteSeek` before admitting new frames.

## Threading

`MediaSource` and both handles are `Send`: open on one thread and move the
source and handles to a single decode worker. One worker per source — its
audio/video pulls are sequential, and any pull may advance the shared demuxer.
All shared state is behind one short-lived mutex: it covers
`MediaFile::next_output()` (demux + decode of the shared decoder state) and the
queue/stat bookkeeping, and is released before returning to the caller. Two
threads pulling at once are memory-safe but unsupported: demux order, and thus
frame order, becomes arbitrary. Keep `stats`/`pending`/`last_error` checks on
the worker or after it stops pulling.

## Probe

`media_playback_probe <file> [--seconds 3] [--seek N]... [--slice-ms 100]
[--device] [--worker]` plays headless when `NOVA_MUTE=1` and prints decoded counts, first
and last PTS, effective/container channels, clock, adapter queue caps and
counters, fatal/seek/backpressure errors and seek target/actual/first PTS.
`--worker` moves the source and both handles to a spawned thread before the
same run. Run the probe with a release build; debug decoding cannot keep
real-time pace.

## Tests / gaps

`tests/data` has small 7.1/5.1/stereo/mono AAC fixtures (including a 7.1 MP4
with video) and a longer audio-only fixture for the stalled-consumer tests.
`tests/tempo.rs` covers 1x bit-identity, full-file 0.5x/2x output ratios, media
consumption at 3 s windows, seek during tempo and core clock-vs-wall checks.
Real-file tests are env-gated with `NOVA_MEDIA_720P` and
`NOVA_MEDIA_1080P_HEVC` (same as `nova-media`); `NOVA_TEST_SECONDS` changes the
decode window and `NOVA_AUDIO_DEVICE_TEST=1` enables the device underrun test.
Non-4:2:0 HEVC is not representable by the core's YUV420p frame; it is dropped
with a reported error. 8..=16-bit samples are narrowed to 8-bit YUV420p.
The renderer shell still owns window/display integration, frame presentation
and the seek worker that drives `CompleteSeek`.

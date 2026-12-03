# nova-media-playback

Adapter from `nova-media` decoded output to the `nova-playback` sources. No app,
no FFmpeg/mpv, no display or device-specific code and no new codec dependency.

## API

- `MediaSource::open(path)` opens a `nova_media::MediaFile` and selects the first
  video and audio tracks.
- `MediaSource::audio()` returns a `MediaAudioSource` (`nova_playback::AudioSource`).
  It pulls `AudioBlock`s, passes interleaved f32 through at the source rate and
  channels, and lets the `Feeder`/`to_output_channels` do 5.1/7.1 -> stereo
  downmix and resampling.
- `MediaSource::video()` returns a `MediaVideoSource` (`nova_playback::VideoSource`).
  It maps H.264/HEVC planes, stride/crop, bit depth and PTS to owned 8-bit
  YUV420p `VideoFrame`s in display order, and drops frames before a seek target.
- `MediaVideoSource::push_next` captures `PlaybackCore::video_generation()` at
  decode start and pushes with that token. `push_until(core, max_pts)` bounds
  decoding to the audio-master clock.
- `AudioSource::seek` (also `MediaSource::seek`) calls `MediaFile::seek`, which
  resets decoder state and prunes preroll. The core advances the video
  generation on `Seek` and again on a live `CompleteSeek`; callers must await
  `CompleteSeek` before admitting new frames.

## Probe

`media_playback_probe <file> [--seconds 3] [--seek N]... [--slice-ms 100]
[--device]` plays headless when `NOVA_MUTE=1` and prints decoded counts, first
and last PTS, queue counters, seek target/actual/first PTS and errors. Run the
probe with a release build; debug decoding cannot keep real-time pace.

## Tests / gaps

Real-file tests are env-gated with `NOVA_MEDIA_720P` and
`NOVA_MEDIA_1080P_HEVC` (same as `nova-media`); `NOVA_TEST_SECONDS` changes the
decode window and `NOVA_AUDIO_DEVICE_TEST=1` enables the device underrun test.
Non-4:2:0 HEVC is not representable by the core's YUV420p frame and is skipped.
The renderer shell still owns window/display integration, frame presentation
and the seek worker that drives `CompleteSeek`.

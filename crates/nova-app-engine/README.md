# nova-app-engine

App-facing Rust playback engine. One worker owns `MediaSource` (demux/decode),
`PlaybackCore` (transport + audio-master clock) and a surface-free
`OffscreenRenderer` (YUV420p -> BGRA). No FFmpeg/mpv binary, no window, no
display and no `src/**` changes.

## API

- `RustPlayer::open(path, Config) -> Result<Self, Error>` probes the local file,
  creates the clock and spawns `nova-app-engine`. `Config` selects the explicit
  refresh period (60/180/240 Hz) and the bounded frame capacity (default 3).
- `Commands` (cloneable, non-blocking): `Play`, `Pause`, `Seek(seconds)`,
  `SetSpeed`, `SetVolume`, `SetMute`, `Stop`.
- `Event`: `State`, throttled `Position` (10 Hz), `Duration`, `Tracks`, `Ended`,
  `Error`.
- `frames()` yields `VideoFrame { bgra, width, height, pts }` (tight, top-down
  BGRA). Call `FrameReceiver::recycle(frame)` after the texture upload so the
  worker reuses the same allocation. A full frame channel drops the frame and
  recycles its buffer; it never grows.
- `stats()` / `timing()` expose sent/dropped/error counters and decode+render
  p50/p99 for probes.
- `NOVA_MUTE=1` selects `nova-audio`'s headless output; otherwise the device
  path is used.

Small supporting APIs in existing crates:
`OffscreenRenderer::render_yuv_into` (the old `render_yuv` delegates to it),
`MediaSource::tracks`, `AudioSource: Send`, and `PlaybackCore::set_late_drop`
(a 50 ms window keeps 24 fps frames alive across coarse audio chunks).

## Fixtures and probe

`tests/data/h264_aac_720p_3s.mp4` and `..._10s.mp4` are 1280x720 H.264
(baseline, 24 fps, no B-frames) + AAC stereo, generated with local ffmpeg only
to create test data; the crate itself never invokes ffmpeg.

`cargo run --release -p nova-app-engine --bin app_engine_probe -- <file>
[--seconds N] [--refresh N] [--capacity N]` prints frame count, FPS, sent and
dropped frames, decode+render p50/p99, RSS, event errors and end-of-file state.

## Not wired yet

`src/engine.rs` still uses the ffmpeg-sidecar engine. Wiring must replace the
engine-side frame producer with this receiver, map the app commands onto
`Commands`, route `Event` into the existing engine replies/UI state, and keep
the existing playlist/resume/PiP policy in the app layer.

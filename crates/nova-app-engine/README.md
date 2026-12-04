# nova-app-engine

App-facing Rust playback engine. One worker owns `MediaSource` (demux/decode),
`PlaybackCore` (transport + audio-master clock) and converts YUV420p to BGRA in
Rust. No FFmpeg/mpv binary, no window, no display and no second wgpu device.

## API

- `RustPlayer::open(path, Config) -> Result<Self, Error>` probes the local file,
  creates the clock and spawns `nova-app-engine`. `Config` selects the explicit
  refresh period (60/180/240 Hz), the bounded frame capacity (default 3), and
  whether video and audio are enabled. Audio is required by the master clock;
  `audio = false` returns an error so the host can keep FFmpeg.
- `Commands` (cloneable, blocking while the bounded queue is full): `Play`,
  `Pause`, `Seek(seconds)`, `SetSpeed`, `SetVolume`, `SetMute`, `Stop`. A stop
  flag makes sends fail immediately during shutdown. `SetSpeed` is accepted
  only at 1x: `MediaAudioSource` has no tempo path, so other values emit an
  `Error` instead of desynchronising audio and video.
- `Event`: `State`, throttled `Position(seconds, generation)` (10 Hz),
  `Duration`, `Tracks`, `Chapters`, `Ended(generation)`, `Error`. Position and
  Ended carry the seek generation so a host can drop events queued before a
  seek. The event queue is bounded and repeated worker errors are coalesced.
  Chapter metadata is emitted from the container at open; `Seek` navigates to a
  chapter start.
- `frames()` yields `VideoFrame { bgra, width, height, pts, generation }` (tight,
  top-down BGRA). Call `FrameReceiver::recycle(frame)` or `recycle_buffer` after
  the texture upload so the worker reuses the same allocation. `pool_stats()`
  reports allocations and recycles. A full frame channel drops the frame and
  recycles its buffer; it never grows.
- `yuv420p_to_bgra(frame, out)` and `convert_yuv420p_bgra(...)` convert YUV420p
  planes to tight top-down BGRA in safe Rust (BT.709 limited range, 1/32 fixed
  point in 16-lane SIMD via `wide`, bilinear chroma matching the old shader,
  odd dimensions and padded strides). Frames above 16 M pixels are rejected
  before allocation. No wgpu device or readback is created by the player.
- `probe_duration(path)` reads the container duration without starting the
  worker, audio device or renderer, for the host resume guard.
- `stats()` / `timing()` expose sent/dropped/error counters, end media time,
  adapter counts and decode+render p50/p99 for probes. `is_headless()` reports
  the actual audio output mode.
- `NOVA_MUTE=1` selects `nova-audio`'s headless output; otherwise the device
  path is used. If no device can be opened, the core falls back to the same
  wall-paced headless clock so local video still plays. Headless media time
  advances by real elapsed wall time per refresh (not by whole 512-frame feeder
  chunks); device time comes from device-written frames, with a wall-debt
  accumulator so a 4 ms refresh does not feed a full 10.7 ms chunk every time.
- Dropping `RustPlayer` sets a shared stop flag as well as trying `Stop`, so a
  full command queue cannot keep the worker alive.

Small supporting APIs in existing crates:
`MediaSource::tracks`, `AudioSource: Send`, and `PlaybackCore::set_late_drop`
(a 50 ms window keeps 24 fps frames alive across coarse audio chunks).
`PlaybackCore::run_for` now wall-paces headless runs, caps headless pulls to the
elapsed wall interval (prefill still uses full chunks), and no longer ends a
headless run on early audio EOF.

## Fixtures and probe

`tests/data/h264_aac_720p_3s.mp4` and `..._10s.mp4` are 1280x720 H.264
(baseline, 24 fps, no B-frames) + AAC stereo, generated with local ffmpeg only
to create test data; the crate itself never invokes ffmpeg.

`cargo run --release -p nova-app-engine --bin app_engine_probe -- <file>
[--seconds N] [--refresh N] [--capacity N] [--speed N] [--paused]` prints frame
count, FPS, sent and dropped frames, decode+render p50/p99, RSS, event errors and
end-of-file state. `--paused` applies `--speed` before `Play`, so the wall time
is measured from the first media frame.

## Wiring

`src/engine.rs` selects this player by default for supported local files. Remote
sources and the named gaps below stay on FFmpeg. Set `NOVA_ENGINE=ffmpeg` (or
`0`) to force FFmpeg, `NOVA_ENGINE=rust` to force Rust, or `NOVA_ENGINE=auto` to
allow an FFmpeg retry if Rust cannot open a local file. An unset variable and a
Rust open failure return the Rust error instead of silently falling back.

Speed 0.5x-2x is rendered by the Rust engine: `MediaAudioSource` uses a
pitch-preserving WSOLA stage and the transport clock and video deadlines share
the same speed. At 1x the stage is bypassed and samples are unchanged. The only
remaining FFmpeg-only gap, tracked in `FFMPEG_GAPS`:

- audio-disabled playback, because the Rust master clock requires audio.

Audio track switching and embedded subtitle extraction are still FFmpeg-only;
the Rust path reports them as unsupported. Chapters are read from the container
(Symphonia chapter groups plus MP4 `chpl`) and seek through the Rust player.

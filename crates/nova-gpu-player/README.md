# nova-gpu-player

GPU-only video presentation for Nova: decoded YUV420p planes go straight into
R8 textures, the WGSL shader converts limited-range BT.709 and the sampler
scales the image. There is no CPU color conversion, CPU scaling or readback in
the player path.

- `engine` owns `MediaSource`, the decode worker and the `PlaybackCore`
  audio-master clock. Selected frames are tagged with the seek generation.
- `gpu` owns the wgpu surface, the YUV pipeline, aspect-fit uniform and the
  direct plane upload. The swapchain uses `Fifo` at the display refresh.
- `pacing` is pure selection/summary math; the 180/240 Hz pacing test runs
  headless.

The render thread only uploads a frame when a new source frame is due and then
draws a four-vertex quad every refresh. Software HEVC decode stays on the
worker, so decode cost is reported separately from render cost.

```text
cargo run --release -p nova-gpu-player --bin gpu_player -- \
  "D:\movies\The Odyssey 2026 1080p BluRay HEVC x265 5.1 BONE.mkv" \
  --seconds 10 --width 1920 --height 1080 --x 2560 --y 217
```

`NOVA_MUTE=1` selects the headless audio clock. Controls: Space play/pause,
Left/Right seek 5 s, Esc close. The window is borderless windowed at the
requested rectangle; no display-mode, refresh, resolution or HDR changes are
made.

Tests:

```text
cargo test -p nova-gpu-player
```

The GPU readback tests (`tests/gpu_readback.rs`) are the only readback path and
use a surface-free device. `tests/no_cpu_conversion.rs` guards the player path
against CPU converters and readback.

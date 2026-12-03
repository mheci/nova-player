# nova-gpu-player

GPU-only video presentation for Nova. Frames arrive as YUV420p planes and go
straight into `nova-render`'s persistent `GpuVideoSurface`: R8 luma, Rg8
interleaved chroma, stride-aware uploads, WGSL limited-range BT.709 conversion
and linear GPU scaling. The surface is rebuilt only when the decoded source
resolution changes; the player never converts, scales or reads back pixels on
the CPU.

- `engine` owns `MediaSource`, the decode worker and the `PlaybackCore`
  audio-master clock. Selected frames are tagged with the seek generation.
- `gpu` is a thin swapchain presenter over `GpuVideoSurface`. It uploads a
  frame only when a new source frame is due and draws into the acquired
  swapchain view with the surface's own pipeline. Fifo paces presentation at
  the display refresh.
- `pacing` is pure selection/summary math; the 180/240 Hz pacing test runs
  headless.

Software HEVC decode stays on the worker, so decode cost is reported separately
from render cost.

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
use the same persistent surface with a surface-free device.
`tests/no_cpu_conversion.rs` guards the player path against CPU converters and
readback.

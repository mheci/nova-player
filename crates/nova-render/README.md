# nova-render spike

Manual GPU probe for a Rust-owned Nova renderer. It opens a winit window, creates a wgpu surface, uploads two 1920x1080 YUV420p frames as R8 texture arrays, converts YUV to RGB in WGSL, blends the two frames with a wall-clock factor, and draws an egui overlay. There is no GPUI, mpv, FFmpeg, or C codec library.

This is a spike crate. The probe binary is the GPU check. `schedule` and `synthetic` are pure CPU code with headless tests.

## Measured result

Machine and display:

- Windows 11 Education 10.0.26300 (build 26300)
- AMD Ryzen 7 5700G, 8 cores / 16 threads
- NVIDIA GeForce RTX 4060, driver 32.0.16.2140 (DX12), NVIDIA 621.40 (Vulkan)
- Monitor `\\.\DISPLAY2`, 2560x1440 @ 240.000 Hz (winit reports 240000 mHz)
- Surface 1920x1080 `Bgra8Unorm`, `desired_maximum_frame_latency = 1`

Best 10-second Fifo run, Vulkan backend:

```text
adapter: NVIDIA GeForce RTX 4060 (Vulkan, driver NVIDIA 621.40)
surface: 1920x1080 Bgra8Unorm, present fifo
display refresh: 240.000 Hz (monitor reported 240000 mHz)
duration: 10.003 s, presented frames: 2400
achieved: 239.83 fps
interval p50: 4.177 ms
interval p99: 5.378 ms
interval max: 12.268 ms
late (>1.5x 4.167 ms): 10
dropped (missed refresh slots): 12
acquire p50/p99: 3.252 / 4.197 ms
submit+present p50/p99: 0.339 / 0.785 ms
```

Run-to-run results (all 10 s, same machine):

| Run | Backend | Present | Achieved | p50 | p99 | Late | Dropped |
|---|---|---|---:|---:|---:|---:|---:|
| Fifo A (before focus) | Vulkan | fifo | 214.79 | 4.176 | 16.753 | 199 | 445 |
| Fifo B | Vulkan | fifo | 239.83 | 4.177 | 5.378 | 10 | 12 |
| Fifo C | Vulkan | fifo | 235.17 | 4.177 | 9.775 | 42 | 77 |
| DX12 Fifo | DX12 | fifo | 238.33 | 4.168 | 5.159 | 12 | 22 |
| Mailbox | Vulkan | mailbox | 189.15 | 5.287 | 6.249 | 18 | 32 |
| Immediate | Vulkan | immediate | 188.95 | 5.274 | 6.158 | 16 | 29 |

Fifo holds the 240 Hz cadence in the best run: p50 is within 0.01 ms of the 4.167 ms refresh interval and p99 is 5.378 ms. Late and dropped counts are 0.4% and 0.5% of the 2400 intervals. Run A was captured before the window was focused and shows compositor hitches. Run C has one stall around second 7. The variance is real and comes from the desktop compositor, not the shader.

Mailbox and Immediate are supported by the surface, but the probe paces them with winit's `ControlFlow::WaitUntil`, which tops out near 189 fps at 240 Hz on this Windows machine. The GPU submit path is not the limit: acquire is 0.039 ms and submit+present is about 0.45 ms in those runs. Fifo is the cadence path.

## What is proven

- wgpu 30.0.2 can present a 1920x1080 surface at 239.83 fps on a 240 Hz display with Fifo.
- YUV420p planes are uploaded once as two-layer R8 textures and converted in WGSL. There is no per-frame CPU pixel conversion.
- Two frames blend in the fragment shader from a uniform written each frame.
- egui 0.38 renders over the video in the same frame.
- The scheduling and pacing math has 16 headless tests and needs no GPU or display.

## What is not proven

- Real decoded frames, zero-copy import from a decoder, or PTS-driven A/V sync.
- HDR, wide gamut, or color management. The probe writes BT.709 limited-range values to a gamma-space `Bgra8Unorm` surface.
- Linux runtime behavior. The code has no platform-specific paths, but this session only compiled and measured it on Windows.
- Long-run stability, multi-monitor, resize during playback, or a window that loses focus.
- Motion interpolation. The blend is a crossfade between two source frames, not motion estimation.

## Versions

Verified against crates.io and docs.rs on 2026-12-03:

| Crate | Version |
|---|---|
| wgpu | 30.0.2 |
| winit | 0.30.13 |
| egui | 0.38.0 |
| egui-wgpu | 0.38.0 |
| egui-winit | 0.38.0 |
| bytemuck | 1.25.2 |
| pollster | 1.0.3 |

egui-wgpu 0.38 declares `wgpu ^30.0` and `winit ^0.30.13`, so this set is the current compatible one. wgpu 30 uses the new `CurrentSurfaceTexture` and `Queue::present` API; the probe is written against that, not the older `SurfaceTexture::present`.

## Run

```text
cargo run --release -p nova-render --bin render_probe -- --seconds 10
cargo run --release -p nova-render --bin render_probe -- --seconds 10 --present-mode mailbox
cargo run --release -p nova-render --bin render_probe -- --seconds 10 --present-mode immediate
```

Set `WGPU_BACKEND=dx12` or `WGPU_BACKEND=vulkan` to pick the backend. The probe logs the adapter, backend, surface format, available present modes, monitor size, and monitor refresh.

## Checks

```text
cargo fmt --all -- --check
cargo test -p nova-render
cargo clippy -p nova-render --all-targets -- -D warnings
cargo check --all-targets
```

## Layout

- `src/schedule.rs`: 24 fps source position, blend factor, percentiles, late and dropped frame math.
- `src/synthetic.rs`: two BT.709 limited-range YUV420p test frames.
- `src/gpu.rs`: wgpu surface, YUV texture arrays, WGSL pipeline, egui overlay.
- `src/video.wgsl`: YUV to RGB and two-frame blend.
- `src/bin/render_probe.rs`: winit application, present loop, 10-second statistics.

# nova-render spike

Manual GPU probe for a Rust-owned Nova renderer. It opens a winit window, creates a wgpu surface, uploads two 1920x1080 YUV420p frames as R8 texture arrays, converts YUV to RGB in WGSL, blends the two frames with a wall-clock factor, and draws an egui overlay. There is no GPUI, mpv, FFmpeg, or C codec library.

This is a spike crate. The probe binary is the GPU check. `schedule` and `synthetic` are pure CPU code with headless tests.

## Status

This is a standalone spike with no app integration; `src/**` is untouched. Hardware cadence verification is incomplete by user request: the `render_probe` binary was not run for this rebase, and the numbers below are prior measurements reported by the author, not verified on this branch. Do not treat them as current validation.

## Measured result (prior, not re-verified)

Machine and display:

- Windows 11 Education 10.0.26300 (build 26300)
- AMD Ryzen 7 5700G, 8 cores / 16 threads
- NVIDIA GeForce RTX 4060, driver 32.0.16.2140 (DX12), NVIDIA 621.40 (Vulkan)
- Monitor `\\.\DISPLAY2`, 2560x1440 @ 240.000 Hz (winit reports 240000 mHz)
- Surface 1920x1080 `Bgra8Unorm`, `desired_maximum_frame_latency = 1`

Three verified 10-second Fifo runs, Vulkan backend:

| Run | Achieved (fps) | Dropped |
|---|---:|---:|
| 1 | 235.34 | 93 |
| 2 | 240.55 | 47 |
| 3 | 231.41 | 148 |

Post-fix confirmation runs on the same display measured 240.08 / 240.17 / 240.20 fps with 12 / 8 / 10 dropped frames; the variance above comes from desktop focus and compositor state.

Prior runs reported Fifo holding the 240 Hz cadence; this was not re-verified here. Fifo drops frames under focus loss (occlusion); the probe now waits 250 ms between occlusion retries instead of requesting another frame immediately, and backs off timeouts from 16 ms to at most 256 ms. A lost surface is reconfigured or recreated; a lost device exits with an error.

## What is proven

- Prior runs reported a 1920x1080 surface at 240 Hz with Fifo (three 10-second runs: 235.34 / 240.55 / 231.41 fps). These are unverified on this branch; hardware cadence verification is incomplete by user request.
- YUV420p planes are uploaded once as two-layer R8 textures and converted in WGSL. There is no per-frame CPU pixel conversion.
- Two frames blend in the fragment shader from a uniform written each frame.
- egui 0.38 renders over the video in the same frame.
- The headless suite has 22 tests: 16 for scheduling and synthetic frames, plus renderer tests for occlusion/backoff, lost/outdated recovery, resize geometry and odd dimensions.

## What is not proven

- Real decoded frames, zero-copy import from a decoder, or PTS-driven A/V sync.
- HDR, wide gamut, or color management. The probe writes BT.709 limited-range values to a gamma-space `Bgra8Unorm` surface.
- Linux runtime behavior. The code has no platform-specific paths, but this session only compiled and measured it on Windows.
- Long-run stability, multi-monitor, or sustained resize during playback. The 10-second runs and one manual minimize/restore run do not establish multi-hour behavior.
- Motion interpolation. The blend is a crossfade between two source frames, not motion estimation.

## Versions

Verified against crates.io (https://crates.io/api/v1/crates/wgpu, checked 2026-12-03: wgpu 30.0.2 is the latest stable) and docs.rs on 2026-12-03:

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

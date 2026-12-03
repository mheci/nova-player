# nova-render spike

Manual GPU probe for a Rust-owned Nova renderer. It opens a winit window, creates a wgpu surface, uploads two 1920x1080 YUV420p frames as R8 texture arrays, converts YUV to RGB in WGSL, blends the two frames with a wall-clock factor, and draws an egui overlay. There is no GPUI, mpv, FFmpeg, or C codec library.

This is a spike crate. The probe binary is the manual windowed GPU check. `schedule` and `synthetic` are pure CPU code with headless tests; `offscreen` is a headless YUV-to-RGBA bridge that never opens a window or surface.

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
- The headless suite has 41 tests: scheduling, synthetic frames, renderer state/geometry, seven offscreen tests (known colors, top-down orientation, odd/stride handling, invalid inputs, reused output and 1920x1080 readback) and twelve persistent-surface tests (known colors, orientation, odd/stride, differing U/V strides, tight final rows, resize, steady-state pool, invalid inputs, sRGB rejection, pre-upload black, GPU scaling and 1080p/4K timing).

## Offscreen bridge

`src/offscreen.rs` exposes `OffscreenRenderer::new()` (or `new_with_adapter`) and
`render_yuv(width, height, y, u, v, y_stride, uv_stride, ColorSpace::Bt709Limited)`.
It creates a device from `InstanceDescriptor::new_without_display_handle()`, uploads
the three YUV420p planes (respecting byte strides and row padding), runs the shared
shader into an offscreen `Rgba8Unorm` texture, and returns tightly packed RGBA8
(4 bytes per pixel, no row padding). Odd dimensions use `div_ceil(2)` chroma;
malformed planes return `RenderError` instead of panicking, and frames over 16 M
luma samples are rejected. `nova-render` does not depend on `nova-playback`.

**Orientation contract:** input luma/chroma row 0 is the top row, and output RGBA
row 0 is the top row. `vs_main_offscreen` in `src/video.wgsl` flips V for this path
only; the windowed probe keeps `vs_main`, so `render_probe` semantics are unchanged.
A 5x4 row-gradient regression test pins this contract.

**Timing caveat:** debug runs measured 146.53 ms and 153.21 ms for 1920x1080
submit+readback on this machine; the verifier measured 23–26 ms on another.
Neither is a steady-state playback figure: each call repacks the three planes
into tight `Vec`s and uploads both array layers (the first call at a size also
allocates the textures, bind group, target and readback buffer), and the number
depends on backend and adapter. No window, surface, event loop or display
setting is involved.

## Persistent GPU video surface

`src/video_surface.rs` adds `GpuVideoSurface`, the windowed counterpart with no
readback:

```rust
let mut video = GpuVideoSurface::new(&device, &queue, width, height, surface_format)?;
video.upload(Yuv420pPlanes { y, u, v, y_stride, u_stride, v_stride })?;
video.render(&mut encoder, &swapchain_view);
// On a source-resolution change only:
video.resize(new_width, new_height)?;
```

Luma is one `R8Unorm` texture and chroma is one interleaved `Rg8Unorm` texture.
The plane textures, bind group, pipeline, sampler and fixed chroma interleave
buffer are created once and rebuilt only when the dimensions change; a
same-size `resize` is a no-op. Uploads call `Queue::write_texture` directly from
the caller's per-plane strides and never allocate a per-frame `Vec`; the last
row may be tight. `render` draws into a caller-provided view, clears it to black
first, and scales to any target size with the linear sampler. Until the first
upload after construction or a resize, the pass only clears, so uninitialized
planes are never sampled. sRGB target formats are rejected because the shader
already writes gamma-encoded BT.709 values. `bind_group()`, `bind_group_layout()`
and `pipeline()` are exposed for a caller-owned pass or viewport. `PoolStats`
reports rebuilds, frames and persistent bytes.

Release timing on this machine (RTX 4060, 300 frames, render-thread
upload+render+submit, no GPU wait):

| Size | `GpuVideoSurface` p50 / p99 | Cached offscreen path p50 / p99 |
|---|---:|---:|
| 1920x1080 | 0.80 / 0.99 ms | 1.78 / 2.13 ms |
| 3840x2160 | 3.05 / 3.49 ms | 6.74 / 7.22 ms |

p50 stayed within a few percent across runs; p99 was environment-sensitive and
spiked into the hundreds of milliseconds on a busy desktop for both paths.
Persistent bytes are 3,110,400 B at 1080p and 12,441,600 B at 4K (Y plus UV
textures), plus 1,036,800 B and 4,147,200 B for the CPU chroma interleave
buffer.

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
- `src/offscreen.rs`: headless device, YUV plane upload, offscreen render and RGBA readback.
- `src/video_surface.rs`: persistent R8/Rg8 windowed surface, stride-aware upload, caller-target render.
- `src/video.wgsl`: YUV to RGB, two-frame blend, and the V-flipping offscreen vertex entry.
- `src/video_surface.wgsl`: R8/Rg8 YUV to RGB for the persistent surface (top-down rows).
- `src/bin/render_probe.rs`: winit application, present loop, 10-second statistics.

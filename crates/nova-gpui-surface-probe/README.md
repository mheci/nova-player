# Can GPUI host a GPU YUV surface?

**Answer: no, not on Windows with GPUI 0.2.2.** GPUI has no public custom
texture / shader / surface element hook. Its only image path takes CPU pixels,
and its only native-surface element is macOS-only (`CVPixelBuffer`).
On Windows GPUI owns a private DirectX 11 device and swap chain, so a wgpu or
D3D video surface cannot be injected into its scene.

This crate is a **standalone** winit + wgpu shell that proves the alternative
path: three `R8Unorm` Y/U/V plane textures, WGSL YUV→RGB conversion in the
fragment shader, direct swapchain presentation. It is not referenced by the
app binary or its default settings.

## Exact API blockers (GPUI 0.2.2, cargo registry)

All paths are relative to
`%USERPROFILE%\.cargo\registry\src\index.crates.io-1949cf8c6b5b557f\gpui-0.2.2\`.

1. `src/elements/surface.rs:9-15` — `SurfaceSource` has exactly one variant,
   `Surface(CVPixelBuffer)`, gated `#[cfg(target_os = "macos")]`.
   `src/elements/surface.rs:94-105` — on every other OS `Surface::paint`
   matches `_ => {}` and paints nothing. There is no wgpu/D3D variant.
2. `src/window.rs:3177-3195` — `Window::paint_surface` is
   `#[cfg(target_os = "macos")]` and takes `CVPixelBuffer`. It does not exist
   on Windows.
3. `src/window.rs:3129-3175` — the only public image paint path is
   `Window::paint_image(bounds, corner_radii, Arc<RenderImage>, frame_index,
   grayscale)`. It calls `data.as_bytes(frame_index)` (line 3152) to hand CPU
   bytes to `sprite_atlas.get_or_insert_with`.
4. `src/assets.rs:41-47,70-75` — `RenderImage` is "a cached and processed
   image, in BGRA format" and stores `SmallVec<[Frame; 1]>`; `as_bytes`
   returns `frame.buffer().as_raw().as_slice()`. There is no way to wrap an
   existing GPU texture in a `RenderImage`.
5. `src/platform.rs:714-769` — `AtlasKey`, `PlatformAtlas`, `AtlasTile` and
   `AtlasTextureId` (line 817) are all `pub(crate)`. External crates cannot
   add a custom atlas entry or texture.
6. `src/scene.rs:24-35,67-115` — `Scene` and its primitive vectors are
   `pub(crate)`; `insert_primitive` can only be reached from inside GPUI.
   `Canvas` (`src/elements/canvas.rs:8-19`) exposes only the standard paint
   API, which bottoms out in atlas-backed primitives.
7. `src/platform.rs:11-24` — the `blade` renderer is compiled only for Linux
   with `x11`/`wayland` or macOS with `macos-blade`; Windows uses
   `mod windows` and DirectX. GPUI's `Cargo.toml:37-100` has no `wgpu`
   dependency at all; Windows deps (`Cargo.toml:667-716`) are Direct3D 11.
   The `runtime_shaders` feature (`build.rs:72-75,175-193`) only controls how
   GPUI's own Metal shaders are compiled; it is not an extension point.
8. `src/platform/windows/directx_renderer.rs:39-64,205` — `DirectXRenderer`
   (pub(crate)) owns `IDXGISwapChain1` and calls `Present`. It is created and
   driven by the private `WindowsWindowInner`
   (`src/platform/windows/platform.rs:31,828`).
9. `src/window.rs:4845-4857` — the only public raw-handle escape hatch is
   `HasWindowHandle`/`HasDisplayHandle`, i.e. an HWND, not the device, queue
   or swap chain. Creating a second swap chain on the same HWND would fight
   GPUI's own DirectX presentation rather than compose with it.

## Proposed winit + wgpu shell path

Keep GPUI for UI/chrome, but give video its own winit child window (or move
the whole player shell to winit and embed GPUI-rendered UI via an offscreen
texture). Child-window path:

- winit owns the video HWND; wgpu creates the surface and swap chain there.
- ffmpeg outputs raw `yuv420p`; the decoder writes Y/U/V bytes straight into
  three `R8Unorm` textures via `queue.write_texture`. No BGRA staging buffer,
  no swscale, no readback.
- One full-screen-triangle WGSL pass samples the three planes and converts to
  RGB on the GPU, then presents. Cadence follows the decoded frame counter,
  so the main GPUI window never redraws for video frames.
- PiP is a second winit window sharing the same decoder/scheduler; GPUI views
  dispatch transport actions into that shared state, as they do today.

## Run

```
cargo run -p nova-gpui-surface-probe --bin gpui_surface_probe -- \
  crates/nova-e2e/tests/data/h264_1080p_3s.mp4 10
```

The window is fixed at `(2560, 217)`, `1920x1080`, windowed. No display mode,
refresh rate, resolution or HDR setting is touched.

## Measured 2026-12-04 (RTX 4060, DP-2, 10 s window)

Source `crates/nova-e2e/tests/data/h264_1080p_3s.mp4`, 1920x1080 yuv420p 24 fps,
looped; window client 1920x1080 at (2568,248) (outer 2560,217), `Bgra8Unorm`
FIFO surface, Vulkan backend.

```
decoded frames: 241 | presented frames: 241 | 24.09 present/s
present interval ms: n=240 mean=41.687 p50=41.654 p95=43.516 min=23.508 max=59.428
ffmpeg read ms/frame: p50=1.786 p95=2.740 (first-frame startup outlier 3700 ms)
YUV upload ms/frame: p50=0.688 p95=1.090
surface acquire ms: p50=0.067 p95=0.179
submit+present ms: p50=0.755 p95=1.482
cpu yuv->bgra frames: 0 | conversion: WGSL textureSample(y,u,v)
external: probe CPU 1.672 s / 10 s; nvidia-smi GPU util avg 14.1%, max 23%
```

`CopyFromScreen` returns a white client rect for this Vulkan swapchain;
`PrintWindow(hwnd, hdc, PW_RENDERFULLCONTENT)` captures the actual WGSL output
(the sample's SMPTE color bars), confirming pixels are produced on the GPU.

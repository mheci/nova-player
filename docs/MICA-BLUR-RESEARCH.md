# Backdrop blur for the floating HUD — research notes

Research, 2026-11-28. Findings are from the tree at that time (`src/app.rs`,
`src/theme.rs`, `src/win32.rs`, `src/main.rs`, `src/playback.rs`, `src/mpv.rs`,
`Cargo.toml`) plus the linked vendor docs. Items marked **[unverified]** were
not exercised in that session (no GUI/launch was allowed).

**Implementation status (branch `agent/feat-ui-popout`, 2026-11-29):** option B
was implemented for native — `blurred_hud_image` now area-downsamples to 48 px
and applies two separable 7-tap box passes, painted at 220/255 opacity over a
112/255 dark fill, invalidated on seek/open. Option A (GPU Gaussian) was not
needed. For mpv, option C (Lua `screenshot-raw`) was **not** implemented: it
requires the independent, unverified Z-order flip of step 2 before any blurred
frame could be seen above mpv's topmost HWND. mpv therefore keeps the honest
acrylic approximation described in §1/§3. All GUI appearance remains
**unverified** on this branch (headless/static verification only).

## 1. What the app does today

| Area | Current state | Limit for blur |
| --- | --- | --- |
| Main window | eframe/egui 0.37, `Renderer::Wgpu`, wgpu 30, `with_transparent(true)` unless `NOVA_OPAQUE=1`; Mica via `DwmSetWindowAttribute(DWMWA_SYSTEMBACKDROP_TYPE, DWMSBT_MAINWINDOW)` + `DwmExtendFrameIntoClientArea(-1…)` in `win32.rs:22` | Mica is an opaque, wallpaper-sampled material behind the *whole* window, captured once. It is not a live blur of the video and cannot be limited to the HUD rect. |
| Native HUD | `blurred_hud_image()` (`app.rs:1798`) CPU box-averages the decoded RGB frame to ≤32 px wide, upscaled by wgpu behind the pill, throttled to 150 ms (`app.rs:844`) | Real video-derived pixels, but box + bilinear = blocky gradient, not a heavy Gaussian; runs on the UI thread. |
| mpv HUD | `Playback::try_recv_frame()` returns `None` for mpv (`playback.rs:213`); `hud_band` reserves a strip and the OSC is docked *below* the overlay (`app.rs:1209`, `app.rs:893`); alpha layers only | No frame source; the HUD cannot currently float over mpv video at all. |
| mpv overlay | `STATIC` top-level HWND, `WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW`, owned via `GWLP_HWNDPARENT`, `WM_NCHITTEST → HTTRANSPARENT`, positioned per frame (`win32.rs:56-126`) | Owned popups stay *above* the owner, so egui's HUD is covered by mpv; click-through works only because hit-testing is bypassed. |
| Central panel | `CentralPanel.fill(VIDEO_BG)` = opaque black (`app.rs:22,1233`) | If the overlay were moved behind the main window, this fill would hide it. |

Transparency caveat: on this exact stack (eframe 0.37 / wgpu 30 / winit 0.30),
wgpu's default DX12 presentation (`DxgiFromHwnd`) is opaque; one published
repro requires `WGPU_DX12_PRESENTATION_SYSTEM=Visual` **before wgpu starts** plus
a black class brush for real see-through behaviour. Nova does not set that env
var. **[unverified in this app]** — verify before relying on "video shows
through the main window" for any Z-order flip. See KANAF link below.

## 2. Option comparison

Legend: **Feasible?** in this exact stack; **Latency** = extra frames/ms to the
blur source; **OS** = constraint; **Interaction** = click-through/focus/Z-order
consequence; **Risk** = implementation + maintenance risk.

| Option | Feasible? | Cost / latency | OS / permission | Interaction | Risk |
| --- | --- | --- | --- | --- | --- |
| **A. wgpu render-to-texture + Gaussian shader on decoded frame (native)** | Yes. `cc.wgpu_render_state`, `egui_wgpu::CallbackTrait::{prepare,paint}`, `Renderer::register_native_texture` are public in 0.37. | Two half-res passes at 1/4–1/8 scale; <1 ms GPU, +≤1 frame. No new crate. | None beyond wgpu (Win10+). | None. Keeps current HUD/overlay layout. | **Low** |
| **B. Better CPU blur (two-pass box at 32–64 px)** | Yes; extend `blurred_hud_image` in place. | ~1–3 ms UI thread per 150 ms; blocky-ish but genuinely blurred. | None. | None. | **Very low** |
| **C. mpv `screenshot-raw` via bundled Lua script → named pipe → same GPU path** | Yes in principle: mpv's Lua `pushnode()` converts `MPV_FORMAT_BYTE_ARRAY` to a binary string, and `mp.command_native({"screenshot-raw","video","rgba"})` works from scripts. | 3–8 MB raw copy per capture (1080p RGBA) at ~6–7 Hz; +≤1 frame + throttle. No new crate. | mpv with scripting enabled; Win10+. Script file must ship with Nova. | Requires HUD to be composited over video (see §3). mpv overlay can stay click-through if moved behind main window. | **Medium** |
| **D. mpv `screenshot-to-file` (jpg/png) over IPC → decode → same GPU path** | Yes; `screenshot-to-file` is a normal IPC command. `screenshot-raw` is **not** usable over JSON IPC (mpv's JSON writer has no byte-array case). | 0.1–1 MB/frame, encode+disk+decode ≈50–200 ms; needs a JPEG/PNG decoder crate. | Any mpv. | Same Z-order issue as C. | **Medium** (partial-file races, extra dependency) |
| **E. Separate small topmost HWND with DWM acrylic (`DWMSBT_TRANSIENTWINDOW`)** | Only for a plain composition window: real Win11 acrylic needs `WS_EX_NOREDIRECTIONBITMAP` (VLC explicitly checks this) and then *all* content must come from composition visuals, not a wgpu HWND swapchain. | Compositor blur, ~1 frame, GPU-heavy. | **Win11 22621+**; acrylic goes solid when window deactivates, battery saver on, or Transparency effects off. | Needs HUD controls in another window (second eframe viewport or D2D/DirectComposition). `WS_EX_NOACTIVATE`+`WS_EX_TOOLWINDOW` needed to avoid focus/taskbar; winit rewrites styles on state changes, so a subclass guard is needed. | **High** |
| **F. Windows.UI.Composition `CreateHostBackdropBrush` + Gaussian effect** | Technically the true "OS acrylic on a subregion" answer (what Terminal/Avalonia use), but in Rust: windows crate has `UI::Composition` yet **not** Win2D's `GaussianBlurEffect` effect graph — Microsoft ships only a C++ header shim implementing `IGraphicsEffectD2D1Interop`. | Compositor-side, no CPU readback. | Win10 1809+; `DWMWA_USE_HOSTBACKDROPBRUSH`, `DispatcherQueue`, `DesktopWindowTarget`, `WS_EX_NOREDIRECTIONBITMAP`. | Same second-window/Z-order/focus issues as E; edge-sync between wgpu and composition frames is a known flashing problem. | **Very high** |
| **G. `DwmEnableBlurBehindWindow` / `SetWindowCompositionAttribute` accent blur** | No. `DwmEnableBlurBehindWindow` supports an `HRGN`, but Microsoft documents that it produces no blur from Windows 8 on. `SetWindowCompositionAttribute` is undocumented, whole-window, no region/radius, reported non-functional on Win11 and can break shadows. | n/a | Win7/Vista or Win10 hack only. | Whole window, not a subregion. | **Avoid** |
| **H. Layered windows (`WS_EX_LAYERED`, `UpdateLayeredWindow`)** | No blur — per-pixel/per-window alpha only; would force GDI drawing of every HUD pixel. | CPU per frame. | All Windows. | Click-through layer can't host buttons. | **Avoid** |
| **I. Windows Graphics Capture of mpv HWND** | Yes but overkill: `IGraphicsCaptureItemInterop::CreateForWindow`, D3D11 frame pool, share texture into wgpu. | ~1 frame, D3D11 device + cross-API copy. | Win10 1903+; yellow border (Win11 can suppress with `Borderless` consent); fails for exclusive fullscreen/MPO/hybrid-GPU. | No change to input, but heavy machinery. | **High** |
| **J. `PrintWindow(PW_RENDERFULLCONTENT)` / `BitBlt` of overlay** | Unreliable: D3D flip-model/DirectComposition content commonly comes back black; CPU readback at video resolution. | tens of ms. | All Windows. | none | **Avoid** |
| **K. libmpv render API (`mpv_render_context_render` to FBO)** | Would solve everything cleanly (render mpv into an offscreen D3D11 texture, sample it in wgpu), but requires replacing the separate mpv process with in-process libmpv, D3D11↔wgpu sharing, and strict render-thread rules. | GPU only, best possible. | ships libmpv. | Full rewrite of `mpv.rs`/`playback.rs`. | **Very high** |
| **L. mpv `--glsl-shader` bottom-band blur** | Possible: render the blur into the mpv video itself with a `vo=gpu-next` hook keyed on screen Y. | GPU in mpv, no readback. | Syntax explicitly "not stable", version-sensitive. | Still needs HUD above the overlay (Z-order). | **Medium-high** |

## 3. Recommended paths

### Native (recommended: A, with B as the minimal fallback)

Keep the decoded-frame pipeline, but replace the CPU box downsample with a
two-pass separable Gaussian on the GPU:

1. In `NovaPlayer::new`, take `cc.wgpu_render_state`: `device`, `queue`,
   `target_format`, and `renderer.write()`.
2. Create input/blur textures (`Rgba8Unorm`, `RENDER_ATTACHMENT | TEXTURE_BINDING |
   COPY_DST`) at a small size (e.g. 1/8 of the HUD rect, min 16×16). On each
   new `VideoFrame`, `queue.write_texture()` the RGBA bytes into the input.
3. Two `RenderPipeline`s (horizontal, vertical) with a 5–9 tap WGSL Gaussian;
   run them in `CallbackTrait::prepare` using the passed `CommandEncoder`, or in
   a small `CommandBuffer` returned from `prepare`.
4. Register the output view with `egui_wgpu::Renderer::register_native_texture`;
   keep the returned `egui::TextureId` in `NovaPlayer` and draw it with
   `painter.image(id, pill, …)` exactly where `hud_blur` is drawn today. Re-register
   via `update_egui_texture_from_wgpu_texture` on resize.
5. Only do work when the OSC is visible and a new frame arrived (existing
   `last_hud_blur` throttle can stay at 150 ms, or be lowered).

Why: true heavy blur, no OS/version constraints, no new dependencies, no change
to the click-through model. Fallback B = keep `painter.image` but make
`blurred_hud_image` a two-pass box blur at 48–64 px, still throttled; ~10 lines.

### mpv (recommended: C, plus a Z-order flip; E only if OS-grade acrylic is mandatory)

Step 1 — get a frame source. Ship a tiny Lua script with Nova and pass
`--script=<path>` to mpv:

```lua
local pipe = assert(io.open([[\\.\pipe\nova-blur-<id>]], "wb"))
mp.add_periodic_timer(0.15, function()
  local r = mp.command_native({"screenshot-raw", "video", "rgba"})
  if r and r.data then
    pipe:write(r.w .. " " .. r.h .. "\n")        -- text header (LuaJIT has no string.pack)
    pipe:write(r.data)                          -- binary RGBA
    pipe:flush()
  end
end)
```

Nova opens that pipe on a worker thread, reads header+payload, and feeds the
same box/GPU downsample as the native path into `hud_blur`. Use `video` (no OSD
or subtitles) so subs stay crisp on top. Handle pipe disconnect when mpv exits.
**[unverified]**: mpv's Lua `io` to a named pipe and timer behaviour on 0.4x;
spike it first. Simpler alternative D: `screenshot-to-file <temp>.jpg` from
`src/mpv.rs`'s existing IPC, wait for the reply, then decode; add a small JPEG
decoder crate and delete the temp file. Never read the screenshot file before
the command reply (partial-write race).

Step 2 — let the HUD float over the video. Today the mpv overlay is owned by the
main HWND, so it is always above egui. **[unverified]** smallest change: remove
the `GWLP_HWNDPARENT` ownership (or own the overlay from a hidden helper window
that sits below main), raise the main window with `SetWindowPos(HWND_TOP, …)`
after overlay creation/resize, and make `CentralPanel` transparent in mpv mode
(instead of `VIDEO_BG`). Keep the overlay's `WS_EX_TRANSPARENT | WS_EX_NOACTIVATE`
and `HTTRANSPARENT` proc so pointer input still lands in egui. Then the existing
`osc_visible` logic can be relaxed: the OSC no longer needs to be permanently
docked, and fullscreen auto-hide works normally.

Step 3 — draw the blurred frame behind the pill with the same GPU texture as
native. Everything else (border, highlight, shadow, hover detection) is unchanged.

Step E (only when a true compositor material is required): create a separate
`WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE` window sized to
the HUD rect, above the mpv overlay, set `DWMWA_SYSTEMBACKDROP_TYPE =
DWMSBT_TRANSIENTWINDOW`, and put the buttons in a second transparent eframe
viewport above it. Budget for: Win11-only, acrylic falling back to solid when
inactive/battery-saver/transparency-off, winit style-rewrite subclass guard,
second-viewport state sharing, and edge-sync flicker.

## 4. Avoid

- Treating `DWMWA_SYSTEMBACKDROP_TYPE` as a subregion API — it is per-window,
  full-bounds, and Mica samples the wallpaper once (Microsoft docs).
- `DwmEnableBlurBehindWindow` for blur (no effect Win8+); using it only for its
  alpha side effect is fine but is not blur.
- `SetWindowCompositionAttribute` — undocumented, whole-window, no radius,
  widely reported broken on Win11 and hostile to shadows/other DWM attributes.
- `screenshot-raw` over the existing JSON IPC: mpv's `json_append` has no
  `MPV_FORMAT_BYTE_ARRAY` case, so it cannot be serialized. Use the client API
  (Lua/C) or `screenshot-to-file`.
- `PrintWindow`/`BitBlt` on a D3D flip-model overlay, and WGC for a blur-only
  feature.

## 5. Documentation

- DWM window attributes / system backdrops: https://learn.microsoft.com/en-us/windows/win32/api/dwmapi/ne-dwmapi-dwmwindowattribute and https://learn.microsoft.com/en-us/windows/win32/api/dwmapi/ne-dwmapi-dwm_systembackdrop_type
- Mica/Acrylic (Win32 notes, transient-only acrylic, disable conditions): https://learn.microsoft.com/en-us/windows/apps/design/style/mica , https://learn.microsoft.com/en-us/windows/apps/design/style/acrylic , https://learn.microsoft.com/en-us/windows/apps/develop/ui/system-backdrops
- `DwmEnableBlurBehindWindow` "no blur since Windows 8": https://learn.microsoft.com/en-us/windows/win32/api/dwmapi/nf-dwmapi-dwmenableblurbehindwindow and https://learn.microsoft.com/en-us/windows/win32/dwm/blur-ovw
- Composition visual layer from Win32 / backdrop brushes: https://learn.microsoft.com/en-us/windows/uwp/composition/using-the-visual-layer-with-win32 and https://learn.microsoft.com/en-us/uwp/api/windows.ui.composition.compositioneffectbrush?view=winrt-28000
- Win11 native acrylic requires `WS_EX_NOREDIRECTIONBITMAP` (VLC implementation): https://github.com/videolan/vlc/blob/50fca9d2/modules/gui/qt/maininterface/win32windoweffects_module.cpp
- egui/wgpu custom rendering: https://docs.rs/egui-wgpu/latest/egui_wgpu/trait.CallbackTrait.html and https://docs.rs/egui-wgpu/latest/egui_wgpu/struct.Renderer.html
- eframe multi-viewport: https://docs.rs/egui/latest/egui/viewport/index.html
- eframe 0.37 + wgpu 30 Windows transparency specifics: https://kanaf.info/en/posts/tips/egui-osd-window/
- mpv screenshot commands (`screenshot-raw` byte array, `screenshot-to-file`): https://github.com/mpv-player/mpv/blob/master/DOCS/man/input.rst
- mpv JSON IPC and writer (no byte-array serialization): https://github.com/mpv-player/mpv/blob/master/DOCS/man/ipc.rst and https://github.com/mpv-player/mpv/blob/master/misc/json.c
- mpv Lua `pushnode` byte-array → binary string: https://github.com/mpv-player/mpv/blob/master/player/lua.c
- mpv render API: https://github.com/mpv-player/mpv/blob/master/include/mpv/render.h
- Windows Graphics Capture: https://learn.microsoft.com/en-us/windows/apps/develop/media-authoring-processing/screen-capture and https://learn.microsoft.com/en-us/windows/win32/api/windows.graphics.capture.interop/nf-windows-graphics-capture-interop-igraphicscaptureiteminterop-createforwindow
- DXGI flip model vs blit model: https://learn.microsoft.com/en-us/windows/win32/direct3ddxgi/dxgi-flip-model

## 6. Bottom line

Native blur is a contained GPU job (A/B). mpv blur is two independent problems:
a *frame source* (C/D, not the JSON IPC's `screenshot-raw`) and *Z-order* so the
HUD can actually sit over the video. OS acrylic (E/F) gives the nicest material
but drags in Win11-only behaviour, a second window and focus/style hazards. Do
not spend effort on DWM blur-behind, the undocumented composition attribute, or
screen/window capture APIs for this feature.

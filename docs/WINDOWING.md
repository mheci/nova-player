# Windowing, chrome & mpv overlay reference

**Scope / method:** static read of `src/main.rs`, `src/app.rs`, `src/win32.rs`,
`src/mpv.rs`, `src/settings.rs`, `README.md`, `docs/DESIGN.md`, `docs/BRAND.md`,
`AUDIT.md`, `TEST-MATRIX.md`, `QA-REPORT.md`. No app was launched, no window was
moved, and no monitor was enumerated. Live z-order, DPI and taskbar behavior are
**unverified** (`AUDIT.md` "Not checked", `TEST-MATRIX.md` many rows `NOT RUN`).

## Window creation

`main.rs:14-32` builds `eframe::NativeOptions`:

- `ViewportBuilder::default().with_title("Nova Player").with_app_id("nova-player")`.
- `.with_decorations(false)` — borderless; all chrome is drawn in egui.
- `.with_transparent(transparent)` where
  `transparent = NOVA_OPAQUE env var absent && Settings::load().window_transparent`.
  **Read once at startup**; toggling "Transparent window background" in Settings
  has no effect until restart (`AUDIT.md` finding 14).
- `.with_min_inner_size([640, 400])`, `.with_inner_size([1280, 760])`.
- `.with_drag_and_drop(true)`, `.with_icon(IconData from assets/nova.rgba, 256×256)`
  (runtime taskbar/window icon; the icon is **not** embedded in the EXE — README /
  `BRAND.md`).
- `renderer: eframe::Renderer::Wgpu`.

The normal window outer rect is persisted in `Settings.window_geometry` on a
graceful normal (non-maximized, non-fullscreen) exit and restored via the
viewport builder on the next launch. Without saved geometry, the window is
centered on the monitor containing the cursor. The `DISPLAY2` policy in
`tools/qa` is a **QA harness** rule, not app behavior. Fullscreen targets
whichever monitor the window is currently on (egui
`ViewportCommand::Fullscreen`); this is unverified. Maximized/fullscreen state
and monitor selection are not otherwise persisted.

The real top-level HWND is discovered by enumerating the current process's
visible `Window Class` window. Do **not** use eframe's raw window handle on
eframe 0.37: it exposes the internal `Winit Thread Event Target` 16x16 window,
which caused chrome/overlay/drag operations to target the wrong window.

## Custom titlebar

`NovaPlayer::ui` draws a 40 px (`theme::TITLEBAR_H`) top panel, hidden in
fullscreen. The panel reserves 7 px top / 8 px right so the north/east resize
grips cannot cover the controls. Left: a real 20×20 Nova texture loaded from
`assets/nova.rgba` (rounded corners; the taskbar/window icon is still the 256×256
`IconData` in `main.rs`), then one truncating label containing a 14 pt Segoe UI
Semibold media title and a subdued 13 pt `— Nova Player` suffix. Right, laid out
right-to-left: **Close, Maximize/Restore, Minimize**, each a framed
`36×30` button with hover/pressed backgrounds and tooltips; close turns red on
hover.

- **Drag:** measured from the button cluster, with an 8 px inset;
  `Sense::click_and_drag()` + `ViewportCommand::StartDrag`.
- **Maximize/Restore / Double-click / Minimize / Close:** unchanged commands;
  the maximize icon follows `i.viewport().maximized` and close still saves resume
  and settings first.

A 28 px menu bar sits below, aligned to the titlebar's 12 px left padding, and is
also hidden in fullscreen.

## DWM Mica, corners and resize

`apply_window_chrome(hwnd, mica)` (`src/win32.rs`), called once on the first frame
the HWND is available, and `ensure_resizable(hwnd)` called every non-fullscreen
frame:

- `DwmSetWindowAttribute(DWMWA_USE_IMMERSIVE_DARK_MODE, 1)`.
- `DwmSetWindowAttribute(DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND)` — rounded
  DWM corners (attribute 33). The transparent titlebar top lets the rounded mask
  show through.
- Add `WS_THICKFRAME` to `GWL_STYLE` (winit strips it for undecorated windows).
  Because winit rewrites the style on maximize/fullscreen/visibility changes,
  `ensure_resizable` re-adds it each frame; it is skipped while fullscreen.
- When `settings.mica`: `DwmSetWindowAttribute(DWMWA_SYSTEMBACKDROP_TYPE,
  DWMSBT_MAINWINDOW)` and `DwmExtendFrameIntoClientArea(-1…)`. All HRESULTs are
  ignored; best-effort only.

Eight invisible 7 px `egui::Area` grips (N/S/E/W/NE/NW/SE/SW) call
`ViewportCommand::BeginResize(dir)` on `drag_started()`, set matching resize
cursors on hover, and are created after the OSC but before the settings sheet.
They do not overlap the titlebar buttons (7 px top gap), menu bar (12 px left),
or OSC pill (12 px bottom gap). Right-edge grips are suppressed while the
playlist is open so its own resize grip/scrollbar keeps those pixels. Min-size
is winit's `640×400`.

Asymmetry: enabling Mica later in the same session applies it (the flag stays
false while the setting is off), but **disabling** it never removes the backdrop —
there is no removal path. `theme::visuals().panel_fill = TRANSPARENT` is what lets
Mica show through panels. `NOVA_OPAQUE=1` forces an opaque window.

## mpv overlay HWND

`src/win32.rs:53-138`. Because a transparent wgpu/eframe window hides child HWNDs,
mpv cannot render into a true child of the render surface. Instead:

- `create_video_overlay(owner)` creates a **top-level owned** `STATIC` window:
  `WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW` and
  `WS_POPUP | WS_VISIBLE | WS_CLIPCHILDREN | WS_CLIPSIBLINGS`, initial rect
  `0,0,16,16`, `hWndParent = owner`; `GWLP_HWNDPARENT` is also set explicitly.
- It is subclassed with `overlay_proc`, which returns `HTTRANSPARENT` for
  `WM_NCHITTEST`. `WS_EX_TRANSPARENT` alone only affects paint order; the
  hit-test is what actually makes mouse/right-click input pass through to egui.
  `WS_EX_NOACTIVATE` keeps it from taking focus. `WS_EX_TOOLWINDOW` is intended
  to keep it out of the taskbar/Alt-Tab (actual behavior unverified — `AUDIT.md`).
- mpv is launched with `--wid=<overlay HWND>` and renders into it. Creation is
  lazy: only when an mpv file/URL actually opens and a parent HWND exists;
  otherwise the open is deferred via `pending_open` / `pending_url_play`.
- `place_video_overlay()` (`win32.rs:99-126`) hides the overlay with `SW_HIDE`
  when `w<=0`, `h<=0` or `!visible`; otherwise `ClientToScreen(parent, &origin)`
  translates the parent's client origin, then
  `SetWindowPos(hwnd, None, origin.x+x, origin.y+y, w, h,
  SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER)` and
  `ShowWindow(SW_SHOWNOACTIVATE)`.
- **Points → pixels:** egui works in logical points. `app.rs:1330-1348` reads
  `ppp = ctx.pixels_per_point()` every frame and sends
  `round(rect.min.x * ppp)`, `round(rect.min.y * ppp)`,
  `max(1, round(width * ppp))`, `max(1, round(height * ppp))` to
  `place_video_overlay`, which adds the `ClientToScreen` origin. This runs **every
  frame**, so window moves/resizes are synced, but fractional scaling and
  mixed-DPI monitor moves have only been exercised on one scale (unverified).
- In native mode the overlay is hidden each frame; `on_exit()` destroys it.

### mpv HUD band

The video canvas is `central.response.rect` minus `hud_band` at the bottom:
`osc_reserve(error.is_some())` in mpv mode, `0` in native mode. `osc_reserve` is
60 px with no error and 84 px with an error (`app.rs:1875-1879` test). It is
**constant for a given error state**, so hiding controls never moves/resizes the
overlay. This keeps mpv's topmost video surface from covering the docked OSC;
errors are drawn inside that same docked bar because anything painted over the
canvas would be hidden by the native overlay.

## Settings pop-out (not a side panel)

`NovaPlayer::draw_settings_popout` runs last in `ui()`: a full-window dim Area
(`Sense::hover`, so it blocks player input) plus a 24 px-inset rounded sheet with
its own fixed header/close (`settings::header`) and a vertically scrollable body
(`settings::show`: Backend, Playback, Appearance, mpv Lua scripts, all 754 mpv
options, Save). The body is sized from `ctx.viewport_rect()`, so it fills 640×400
and maximized windows without a blank or clipped panel. Live volume/mute/speed
application and the 400 ms debounced disk save are unchanged. No second eframe
viewport is used; see `docs/DESIGN.md` for the rationale.

## Fullscreen, always-on-top, minimize/restore

- **Fullscreen:** `toggle_fullscreen()` flips `self.fullscreen` and sends
  `ViewportCommand::Fullscreen(bool)`; reachable via `F`, `F11`, `Esc` (exit),
  View menu, OSC button, and video double-click. Titlebar, menubar and playlist
  panel are hidden; the settings pop-out (if open) stays on top and its resize
  grips are suppressed. Native-mode OSC auto-hides after
  `osc_autohide_secs` (default 2.5 s). **Code/doc mismatch:** `osc_visible`
  includes `|| mpv_mode` (`app.rs:893`), so the OSC is permanently visible in mpv
  mode even in fullscreen, and the 60/84 px band is always reserved. `DESIGN.md`
  lines 72-75 claim mpv fullscreen gives the video the whole screen with an
  auto-hiding OSC — that is not what the current code does.
- **Always-on-top:** `app.rs:742-750` compares cached `window_level_applied` with
  `settings.always_on_top` and sends `ViewportCommand::WindowLevel(AlwaysOnTop |
  Normal)`. It applies live to the **eframe parent only**. The overlay is placed
  with `SWP_NOZORDER` and no `WS_EX_TOPMOST`, so its z-order is not explicitly
  reconciled with the parent; transitions and mixed always-on-top states are
  unverified (`AUDIT.md` finding 14). User mpv option `ontop` is not in
  `RESERVED` and can fight this.
- **Minimize/restore:** only Minimize is a custom button; restore is OS-driven.
  There is no explicit overlay visibility/z-order handler for minimize or
  fullscreen transitions (`AUDIT.md` finding 14).

## Taskbar and icon

- The main window is a normal borderless window (no `WS_EX_TOOLWINDOW`), so it is
  expected to appear in the taskbar; `with_app_id("nova-player")` and the runtime
  `IconData` drive its taskbar identity/icon.
- The overlay is `WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT`, intended
  not to appear in taskbar/Alt-Tab and not to steal focus. `AUDIT.md` records this
  as intent only — actual z-order, DPI and taskbar behavior remain unverified.
- The icon is shipped in `assets/` and set at runtime, but not compiled into the
  EXE (`BRAND.md` documents the one-line integration).

## Known constraints & multi-monitor risks

- **Transparent eframe hides child HWNDs** — the root reason the overlay is a
  separate top-level owned window, with all positioning done manually per frame.
- **Owned overlay / topmost behavior** — docs call it "topmost", but the code sets
  no `WS_EX_TOPMOST` and uses `SWP_NOZORDER`; it is simply an owned popup whose
  z-order Windows manages. It is not synchronized with parent
  always-on-top/minimize/fullscreen state (unverified).
- **DPI / points-to-pixels** — conversion is a per-frame `round(point * ppp)`;
  fractional scale factors and moving between monitors with different DPI can
  introduce up-to-1 px misalignment or a stale rect on the frame a DPI change
  occurs. Mixed-DPI movement is explicitly listed as needing verification in
  `DESIGN.md` and `AUDIT.md`.
- **mpv HUD band** — the reserved strip is permanent in mpv mode (60/84 px) and
  changes with the error state; video never uses the full client area there.
- **Partial persistence** - normal window rect is saved/restored; maximized,
  fullscreen and monitor selection are not; transparency is startup-only;
  disabling Mica at runtime has no effect.
- **mpv option passthrough** — `fullscreen`, `ontop`, `show-in-taskbar`,
  `title-bar`, `include`, `use-filedir-conf` are not in `mpv.rs`'s `RESERVED` list
  and can be set from the options table, potentially conflicting with Nova's
  borderless/embedded design (`AUDIT.md` finding 12).

## Code/doc mismatches & unverified behavior

| Claim | Source | Code reality |
| --- | --- | --- |
| mpv fullscreen OSC auto-hides; video gets whole screen | `DESIGN.md:72-75` | `|| mpv_mode` forces OSC visible; 60/84 px band always reserved |
| Overlay is "topmost" | `DESIGN.md`, `README.md`, `QA-REPORT.md` | Owned `WS_POPUP`, no `WS_EX_TOPMOST`, `SWP_NOZORDER` |
| Transparency / Mica appearance settings apply live | settings UI labels | Transparency is startup-only; Mica can be enabled but not removed at runtime |
| Overlay z-order / DPI / taskbar verified | `README.md` "limited setups" | Unverified; `AUDIT.md` "Not checked"; `TEST-MATRIX.md` many rows `NOT RUN` |
| `pause`/`start`/`loop-file` can override Nova | `AUDIT.md` finding 12 | Stale: all three are in current `RESERVED` |

No GUI, real mpv process, multi-monitor or DPI session was exercised for this
document; all dynamic statements are derived from source and flagged as above.

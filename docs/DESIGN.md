# Nova Player — visual & interaction design

This describes the UI that is implemented today, not a future mock-up. The code
of record is `src/app.rs`, `src/theme.rs` and `src/win32.rs`.

## Chrome and materials

- **Window**: borderless eframe/egui 0.37 (wgpu) window, 1280×760 default,
  minimum 640×400, custom 40 px titlebar. `NOVA_OPAQUE=1` disables transparency.
- **Mica**: applied once to the top-level HWND via `DwmSetWindowAttribute`
  (`DWMWA_SYSTEMBACKDROP_TYPE = DWMSBT_MAINWINDOW`) and immersive dark mode.
  `DwmExtendFrameIntoClientArea` lets Mica show through anything not painted.
  Requires Windows 11 22H2+; on older builds the calls are harmless no-ops and
  the dark background is used instead.
- **Rounded corners**: `DWMWA_WINDOW_CORNER_PREFERENCE` (attribute 33) is set to
  `DWMWCP_ROUND` in `win32::apply_window_chrome`. The custom titlebar is
  transparent at the top and keeps 7 px of top / 8 px of right padding, so no
  square egui fill covers the DWM rounded mask or clips the window buttons.
- **Resizing**: winit strips `WS_THICKFRAME` from undecorated windows; Nova
  re-adds it (`win32::ensure_resizable`, once per frame while not fullscreen)
  and eight invisible 7 px edge/corner grips send
  `ViewportCommand::BeginResize(ResizeDirection)` with matching resize cursors.
  Min-size is enforced by winit; grips are suppressed in fullscreen and while
  the settings pop-out is open, and do not overlap titlebar/menu/OSC controls.
- **Fonts**: Segoe UI, Segoe UI Semibold (title) and Segoe Fluent Icons from
  `C:\Windows\Fonts`, loaded in `theme::install_fonts`; egui defaults remain as
  fallback.
- **Palette**: monochrome/Mica. Near-black/charcoal surfaces, `#F0F0F0` text,
  `#A0A0A0` secondary text. Selection and active items are neutral gray/white;
  the old blue accent is gone. Error remains red for safety.
- **Surfaces**: video canvas is opaque black. Side panels are `#1A1A1A` at
  ~206/255 alpha; the HUD pill is layered translucent `#141414` with a 1 px
  white 11% border, a 10% inner layer, a top highlight and a soft drop shadow.
- **Corners**: windows/menu 12/10 px, HUD 12 px, widgets 6 px; the primary
  play/pause control is circular.
- **Panels**: titlebar 40 px (36×30 window buttons with hover/press states),
  menu bar 28 px aligned to the titlebar's 12 px left padding, playlist panel
  220 px default (160 px minimum). Settings is no longer a side panel.

### Honest blur boundary

- **Native backend — genuine blurred content**: the HUD paints a 48px-wide,
  area-downsampled copy of the current decoded video frame, followed by two
  separable 7-tap box passes (horizontal then vertical), linearly upscaled by
  wgpu/egui behind the controls at 220/255 opacity over a 112/255 dark fill and
  rate-limited to 150 ms. The backdrop is invalidated on seek and file open so
  it cannot show a stale frame. This is real blurred video pixels, not just an
  alpha fill; it is not a full-scene backdrop filter of arbitrary UI.
- **mpv backend — approximation only**: mpv's video is a topmost child HWND that
  eframe cannot sample or blur. The HUD there relies on the DWM-Mica-backed
  window band plus layered translucency, border, highlight and shadow. It is
  **not** acrylic/backdrop blur; no claim of true blur is made for mpv. The Lua
  `screenshot-raw` bridge in `docs/MICA-BLUR-RESEARCH.md` §3 option C was **not**
  implemented: it still needs an unverified Z-order flip before the HUD can sit
  above mpv's video, so it would not have produced a visible blur on its own.
- No new crates or render-pass architecture were added; the approximation is
  deliberate to keep the existing wgpu/egui + child-HWND design intact.

## Layout

1. Custom titlebar: a real 20×20 `assets/nova.rgba` texture (rounded), a
   14 pt semibold media title with a subdued 13 pt "— Nova Player" suffix that
   ellipsizes as one label, then minimise / maximise-restore / close with
   consistent 36×30 hit targets, tooltips and a red close hover. The drag
   region is measured from the button cluster and excludes it.
2. VLC/MBC-style menu bar: Media, Playback, View, Settings.
3. Video canvas: letterboxed (`fit_rect`), click toggles play/pause, double-click
   toggles fullscreen. Audio-only files show a music glyph and the title.
4. Optional right-hand playlist (add / select / remove; next and previous wrap).
5. Settings is an **entire pop-out sheet** (`NovaPlayer::draw_settings_popout`):
   a dimmed full-window backdrop plus a rounded, shadowed panel with its own
   fixed header/close and a scrollable body containing Backend, Playback,
   Appearance, mpv Lua scripts, all 754 mpv options and Save. It scales from
   640×400 to maximized. This is deliberately a modal overlay, not a second
   eframe viewport: eframe 0.37 secondary viewports need a separate renderer
   and z-order/focus sync with the topmost mpv HWND, while a sheet preserves
   `SettingsUi` state, keeps one wgpu renderer and can deterministically hide
   the mpv overlay. See `docs/MICA-BLUR-RESEARCH.md` §3.
6. On-screen controls (OSC): floating `Area` anchored bottom-centre, 8 px gap,
   320–1100 px wide. Seek bar with time labels, transport row, volume, speed
   combo, subtitle toggle, playlist and settings buttons. Errors appear in a
   dedicated 26 px row inside the OSC, truncated in-place with full text on hover.

## mpv embedding constraints

mpv runs as a separate process driven over JSON IPC on a private named pipe.
Its video output targets a Nova-owned, click-through, unfocusable top-level
`STATIC` HWND (`WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW`).

- A transparent wgpu/eframe window hides child HWNDs, so the overlay cannot be
  a true child of the render surface. It is *owned* by the main window and
  positioned in screen pixels every frame using `ClientToScreen` and
  `ctx.pixels_per_point()`; it tracks window resize on the same frame.
- The overlay is clipped to the canvas rect minus the OSC footprint. Errors are
  drawn inside the docked OSC because anything painted over the video canvas
  would be hidden by the native overlay.
- While the settings pop-out is open the overlay is hidden (and the OSC is not
  drawn), so the topmost mpv HWND cannot cover the pop-out; it is restored on
  close without touching `SettingsUi` state.
- In **windowed mpv mode** the OSC is deliberately docked below the overlay and
  stays visible; it cannot float over the video. In **fullscreen mpv mode** the
  code still forces the OSC visible (`|| mpv_mode` in `osc_visible`) and keeps a
  60/84 px band: the "auto-hide gives the video the whole screen" claim below is
  **stale** and is not what the code does.
- In native-backend mode the video is an egui texture, so the OSC may overlap it
  normally; sidecar SRT/VTT text is drawn by Nova, not by FFmpeg.
- Repaint cadence: 33 ms while mpv plays (IPC state is asynchronous), 16 ms for
  native playback, 100 ms when idle.

## Input model

Keyboard shortcuts are mpv-style plus conventional player keys, and are ignored
while a text field has focus (`egui_wants_keyboard_input`):

| Keys | Action |
| --- | --- |
| `Space` / `P` / `K` | Play/pause |
| `←` / `→` | ±5 s; `Shift` ±1 s; `Ctrl` ±60 s |
| `1`–`9` | Seek to 10–90 % |
| `↑` / `↓`, `9` / `0`, `-` / `=` | Volume ±5 % |
| `M` | Mute |
| `[` / `]`, `\` | Speed ÷1.1, ×1.1, reset to 1× |
| `PgUp` / `PgDn` | Previous / next track |
| `S`, `Q` | Stop, quit (quit saves resume position) |
| `F` / `F11`, `Esc` | Fullscreen toggle, exit fullscreen/settings |
| `Ctrl+O`, `Ctrl+,`, `L` | Open file, settings, playlist |

Drag & drop accepts media files and folders; dropping an `.srt`/`.vtt` attaches
it to the current native-backend video. mpv discovers its own sidecars
(`--sub-auto=fuzzy`).

Settings are written to `%APPDATA%\nova-player\settings.json`; slider changes
are coalesced into one save after 400 ms of inactivity. mpv option values are
passed as launch arguments, so most changes apply to the next opened file;
Nova's own volume, mute, speed and subtitle toggle act live.

## Accessibility checklist (current state)

- [x] All transport actions have keyboard shortcuts; focus stays out of the
      video canvas so shortcuts work during playback.
- [x] Text fields suppress global shortcuts, so settings search is usable.
- [x] Icon buttons expose hover tooltips with their shortcut names.
- [x] Primary text `#F0F0F0` on charcoal and neutral gray/white selection meet
      typical dark-UI contrast expectations; measured WCAG ratios are **not**
      formally audited.
- [x] Layout uses egui's point-based coordinates; the mpv overlay is scaled by
      `pixels_per_point()` each frame.
- [ ] Shortcuts are not remappable, and there is no visible shortcut editor.
- [ ] No screen-reader labels for the custom titlebar, OSC icon buttons or
      video canvas; Fluent glyphs are text, not named controls.
- [ ] No high-contrast system theme, no light theme.
- [ ] DPI behaviour has been exercised on one scale only; multi-monitor and
      mixed-DPI movement of the mpv overlay needs verification.
- [ ] No touch/gesture support, no reduced-motion setting (there are no
      animations to disable today), no caption styling UI.

## Explicitly not implemented

mpv console/IPC UI and scripting, EDL, chapters, disc menus, embedded subtitle
decoding or ASS styling in the native backend, true PTS-driven A/V sync,
key remapping, accessibility labels, installer, code signing, auto-update, and
app-icon embedding in the executable (see `BRAND.md`).

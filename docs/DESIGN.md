# Nova Player — visual & interaction design

This describes the UI that is implemented today, not a future mock-up. The code
of record is `src/app.rs`, `src/theme.rs` and `src/win32.rs`.

## Chrome and materials

- **Window**: borderless eframe/egui 0.37 (wgpu) window, 1280×760 default,
  minimum 640×400, custom titlebar. `NOVA_OPAQUE=1` disables transparency.
- **Mica**: applied once to the top-level HWND via `DwmSetWindowAttribute`
  (`DWMWA_SYSTEMBACKDROP_TYPE = DWMSBT_MAINWINDOW`) and immersive dark mode.
  `DwmExtendFrameIntoClientArea` lets Mica show through anything not painted.
  Requires Windows 11 22H2+; on older builds the calls are harmless no-ops and
  the dark background is used instead.
- **Fonts**: Segoe UI + Segoe Fluent Icons from `C:\Windows\Fonts`, loaded in
  `theme::install_fonts`; egui defaults remain as fallback.
- **Palette**: monochrome/Mica. Near-black/charcoal surfaces, `#F0F0F0` text,
  `#A0A0A0` secondary text. Selection and active items are neutral gray/white;
  the old blue accent is gone. Error remains red for safety.
- **Surfaces**: video canvas is opaque black. Side panels are `#1A1A1A` at
  ~206/255 alpha; the HUD pill is layered translucent `#141414` with a 1 px
  white 11% border, a 10% inner layer, a top highlight and a soft drop shadow.
- **Corners**: windows/menu 12/10 px, HUD 12 px, widgets 6 px; the primary
  play/pause control is circular.
- **Panels**: titlebar 28 px, menu bar 26 px, playlist panel 220 px default
  (160 px minimum), settings panel 380 px default (300 px minimum).

### Honest blur boundary

- **Native backend — genuine blurred content**: the HUD paints a 32px-wide,
  box-downsampled copy of the current decoded video frame, linearly upscaled by
  wgpu/egui behind the controls with a 148/255 dark fill and rate-limited to
  150 ms. This is real blurred
  video pixels, not just an alpha fill; it is not a full-scene backdrop filter
  of arbitrary UI underneath.
- **mpv backend — approximation only**: mpv's video is a topmost child HWND that
  eframe cannot sample or blur. The HUD there relies on the DWM-Mica-backed
  window band plus layered translucency, border, highlight and shadow. It is
  **not** acrylic/backdrop blur; no claim of true blur is made for mpv.
- No new crates or render-pass architecture were added; the approximation is
  deliberate to keep the existing wgpu/egui + child-HWND design intact.

## Layout

1. Custom titlebar: app glyph + file title, then minimise / maximise / close.
   The drag region is measured from the right-hand buttons, not guessed.
2. VLC/MBC-style menu bar: Media, Playback, View, Settings.
3. Video canvas: letterboxed (`fit_rect`), click toggles play/pause, double-click
   toggles fullscreen. Audio-only files show a music glyph and the title.
4. Optional right-hand playlist (add / select / remove; next and previous wrap).
5. Optional right-hand settings panel (`src/settings.rs`): backend, playback,
   appearance, and the full searchable mpv option table (754 entries).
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
  `ctx.pixels_per_point()`.
- The overlay is clipped to the canvas rect minus the OSC footprint. Errors are
  drawn inside the docked OSC because anything painted over the video canvas
  would be hidden by the native overlay.
- In **windowed mpv mode** the OSC is deliberately docked below the overlay and
  stays visible; it cannot float over the video. In **fullscreen mpv mode** the
  OSC auto-hides after `osc_autohide_secs` (default 2.5 s) and the video gets the
  whole screen. Mouse movement, hover, pause, scrubbing, settings or an error
  bring it back.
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

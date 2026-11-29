# Nova Player UI design (GPUI)

The eframe/egui front-end has been removed. The player window is a **GPUI 0.2**
application with native Windows decorations.

## Window chrome

- Native Windows 11 titlebar, caption text, icon, minimize/maximize/close,
  drag, snap and edge/corner resizing are provided by the OS. Nova does not draw
  a second titlebar or resize grips.
- `WindowOptions` uses the default native titlebar
  (`appears_transparent: false`) and Windows client-area decorations. The
  content starts below the caption.
- Normal window geometry is persisted in `Settings.window_geometry` (physical
  pixels) and applied to the real top-level `Zed::Window` HWND. A missing
  geometry is centered on the monitor under the cursor.
- The real HWND is discovered by class/title, not eframe's old raw handle. This
  was the source of the earlier 16×16 helper-window/duplicate-chrome bug.

## Player layout

- A compact menu/command row sits below the native caption.
- The video is a GPUI `img(RenderImage)` with `ObjectFit::Contain`, converted
  from decoded FFmpeg RGBA frames to BGRA.
- A solid `#121212` HUD floats bottom-center over the video: play/pause,
  previous/next seek, time labels, seek track, mute/volume steps, speed,
  Settings, Open and Fullscreen.
- Sidecar SRT/VTT cues render as a black-backed white text overlay above the
  HUD.
- No transparency/backdrop blur is used for the HUD; it is intentionally solid.

## Settings

- The Settings control opens a full-content GPUI sheet with a native caption
  above it; no side panel or second renderer.
- Basic playback/appearance toggles are wired. The full 754-option mpv table,
  URL quality prompt and playlist are pending migration to GPUI; they are not
  claimed as complete.

## Colors and type

- Charcoal `#0B0B0C` / `#121212` surfaces, `#E6E6E6` primary text, `#9A9A9A`
  secondary text, red reserved for errors.
- Segoe UI is requested for the GPUI content; native caption typography is
  controlled by Windows.

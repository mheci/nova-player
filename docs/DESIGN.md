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

- A native-style menu bar sits below the caption: **Media**, **Playback**,
  **View**, **Help**, with dropdown items, shortcut hints, check marks and the
  current title/queue position on the right. GPUI paints the bar after the
  video so dropdowns always appear above the player. As in a native menu bar,
  hovering a sibling while a menu is open switches to that menu; hovering with
  no menu open does nothing.
- The video is an explicitly aspect-fit GPUI `RenderImage` (decoded FFmpeg RGBA
  converted to BGRA) centred in the black stage, so letterboxing is exact and
  video is never cropped by the chrome.
- A solid `#151518` HUD floats bottom-centre over the video using icon-only
  controls from Segoe Fluent Icons: previous/next, play/pause, mute, a
  click-and-drag volume track, speed chip, queue, settings and fullscreen.
  There are no text-labelled buttons.
- The queue panel slides in from the right (title, count, current-item accent,
  click-to-play rows). Sidecar SRT/VTT cues render as a black-backed white text
  overlay above the HUD.
- Errors and neutrals use small toasts; magnet metadata uses a dimmed loading
  card. No transparency/backdrop blur is used for the HUD; it is intentionally
  solid.

## Playlists and sessions

- Command-line arguments and **Open** feed one queue. A local `.m3u`/`.m3u8`
  list is parsed (BOM, comments, relative paths and HTTP entries); a playlist
  containing `#EXT-X-*` markers is treated as an HLS media stream instead.
- Reaching EOF opens the next queue item unless Loop file is on. Previous/next
  buttons fall back to ±5 s seeking when the queue has one item.
- The queue, selected index, per-file watch positions and per-file speeds are
  persisted in `Settings`. Positions save every 10 s, on pause and on queue
  changes; finished items are cleared. Startup restores the queue and seeks to
  the saved position when "Remember watch position and last session" is on.
- A magnet link (clipboard **Torrent** button, `T`, or a command-line argument)
  starts a loopback-only `rqbit.exe` sidecar. Metadata resolution runs on a
  worker thread; the largest included media file's HTTP stream is handed to
  FFmpeg. The magnet itself is the queue entry, so session restore re-adds it.

## Settings and help

- Settings opens as a centred modal with a dimmed stage, a compact card,
  pill switches, icon action rows and a scrollable body. There is no second
  renderer and no full-window opaque sheet.
- Playback toggles (hardware decoding, loop, subtitles, remember
  position/session), Open, Torrent, Clear watch history and version/engine
  status are wired. Help opens a keyboard-reference modal from the Help menu.
  The full 754-option mpv table and the yt-dlp URL prompt are pending
  migration to GPUI; they are not claimed as complete.

## Colors and type

- Charcoal `#0B0B0C` / `#121212` surfaces, `#E6E6E6` primary text, `#9A9A9A`
  secondary text, red reserved for errors.
- Segoe UI is requested for the GPUI content; native caption typography is
  controlled by Windows.

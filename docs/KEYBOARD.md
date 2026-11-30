# Keyboard & input reference (GPUI)

Scope: `src/gpui_app.rs` (`GpuiPlayer::handle_key`) and the HUD/menu buttons.
Keys are matched on GPUI's logical key name, so they work on the standard
keyboard layout. Text input is available in the command palette, URL prompt,
settings and keybinding editor. The global keys below come from a hardcoded
table: the keybinding editor saves overrides but does not drive global keys yet.

| Keys | Action |
| --- | --- |
| `Space` / `P` / `K` | Play / pause |
| `Left` / `Right` | Seek -5 s / +5 s |
| `Shift+Left` / `Shift+Right` | Seek -1 s / +1 s |
| `Up` / `Down` | Volume +5 % / -5 % |
| `M` | Mute toggle |
| `F` / `F11` | Fullscreen toggle |
| `N` / `PgDn` | Next playlist item; seeks +5 s when the queue has one item |
| `B` / `PgUp` | Previous playlist item; seeks -5 s for a single item |
| `T` | Open the `magnet:` link on the clipboard |
| `O` / `Ctrl+O` | Open a media file or M3U/M3U8 playlist |
| `Ctrl+Shift+P` | Open the command palette |
| `L` | Toggle the queue panel |
| `Ctrl+S` | Open settings |
| `?` | Keyboard shortcuts |
| `[` / `]` / `\` | Slower / faster / normal speed |
| `Shift+[` / `Shift+]` | Subtitle delay -0.1 s / +0.1 s |
| `.` | Frame step |
| `V` | Take a screenshot |
| `I` | Toggle the media info panel |
| `A` | Toggle A-B loop |
| `Esc` | Close a menu, dialog or the queue |
| `Q` | Quit; session and watch position are saved |

## Mouse

- The menu bar exposes Media, Playback, View and Help dropdowns and the current
  title/queue position.
- The icon-only HUD has previous/next, play/pause, mute, a click-and-drag
  volume track, speed, queue, settings and fullscreen. Hover states are subtle;
  no control uses a text label.
- Seek track: click or drag to seek. The queue rows are click-to-play.
- Windows owns the native titlebar, drag, snap, maximize, and edge/corner
  resizing; Nova applies the dark DWM caption and the bundled app icon.

## Playback behavior

- A list opened from the command line or via **Open** replaces the queue.
- An M3U/M3U8 file with `#EXT-X-*` HLS markers is played as a stream instead of
  being treated as a list.
- Playback advances to the next queue item when the current item reaches EOF,
  unless **Loop file** is enabled.
- On startup with no arguments, the last queue and selected index are restored
  when **Remember watch position and last session** is on (the default).
- Watch positions are saved at most every 10 seconds, on pause, on a queue
  change and when a file ends; completed items drop their resume point.
- Per-file speeds are restored when the item opens, and the speed chip cycles
  0.5x, 0.75x, 1x, 1.25x, 1.5x, 2x and 3x. At the end of the last queue item
  playback pauses instead of looping the whole queue.
- Magnet links are opened by `T`, **Media -> Open magnet from clipboard**, or as
  a command-line argument. A centred loading card reads
  `Fetching torrent metadata...` while rqbit resolves the magnet.
- Fullscreen hides the menu bar and gives the video the whole client area; the
  HUD remains available. `F` / `F11` or the HUD fullscreen icon exits.

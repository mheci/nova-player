# Keyboard & input reference

**Scope / method:** static read of `src/app.rs` (`NovaPlayer::keyboard`, `run_action`, menu bar, OSC),
`src/url_ui.rs`, `src/mpv.rs`, `src/win32.rs`, `src/main.rs`, `README.md`, `docs/DESIGN.md`,
`AUDIT.md`, `TEST-MATRIX.md`. No GUI was launched, no keys were injected. Every `KEY.*`
case in `TEST-MATRIX.md` is `NOT RUN`, so live behavior is **unverified**. This document
describes what the code does, not a passed test result.

## Complete shortcut table

Source: `keyboard()` in `src/app.rs:586-660` and `run_action()` at `app.rs:662-695`.
All bindings use `i.key_pressed(key) && i.modifiers == mods` — an **exact** modifier
match (see [Focus rules](#focus-rules)). `egui::Key::Num0..Num9` are documented by egui
as the digit "from main row or numpad", so either physical key row works.

| Keys | Modifiers | Action | Context / notes | Status |
| --- | --- | --- | --- | --- |
| `Space` | none | Toggle play/pause | At EOF with paused state, restarts from 0 first | README + DESIGN |
| `P` | none | Toggle play/pause | mpv-style alias | README + DESIGN |
| `K` | none | Toggle play/pause | VLC-style alias | README + DESIGN |
| `←` | none | Seek −5 s | `seek_by` clamps to `[0, duration]` | README + DESIGN |
| `←` | `Shift` | Seek −1 s | | README + DESIGN |
| `←` | `Ctrl` | Seek −60 s | | README + DESIGN |
| `→` | none | Seek +5 s | | README + DESIGN |
| `→` | `Shift` | Seek +1 s | | README + DESIGN |
| `→` | `Ctrl` | Seek +60 s | | README + DESIGN |
| `↓` | none | Volume −5 % | | README + DESIGN |
| `↑` | none | Volume +5 % | | README + DESIGN |
| `9` | none | Volume −5 % **and** seek to 90 % | Both actions fire from one press, in that order | **CONFLICT** — README notes it; `AUDIT.md` finding 15 |
| `0` | none | Volume +5 % | Not a seek-to-0 % key; only `1`–`8` are pure seek-percent keys | README + DESIGN |
| `-` | none | Volume −5 % | `Key::Minus`, main row | README + DESIGN |
| `=` | none | Volume +5 % | `Key::Equals`, main row | README + DESIGN |
| `1` … `8` | none | Seek to 10 % … 80 % | Percentage of current duration | README + DESIGN |
| `M` | none | Toggle mute | | README + DESIGN |
| `F` | none | Toggle fullscreen | | README + DESIGN |
| `F11` | none | Toggle fullscreen | | README + DESIGN |
| `Esc` | none | Exit fullscreen; **else** close settings | `if`/`else if`: in fullscreen + settings open, only fullscreen exits; does nothing otherwise | README describes it as "toggle / exit" — **mismatch** |
| `PgDn` | none | Next playlist track | Menus label it `PgDn` | README + DESIGN |
| `PgUp` | none | Previous playlist track | Menus label it `PgUp` | README + DESIGN |
| `S` | none | Stop (seek to 0 + pause) | | README + DESIGN |
| `Q` | none | Quit (save resume position + settings, then close) | | README + DESIGN |
| `[` | none | Speed ÷1.1 | Clamped to 0.05–16× | README + DESIGN |
| `]` | none | Speed ×1.1 | | README + DESIGN |
| `\` | none | Speed reset to 1× | | README + DESIGN |
| `Ctrl+O` | `Ctrl` | Open File dialog (`rfd`) | | README; **omitted from DESIGN.md table** |
| `Ctrl+U` | `Ctrl` | Open URL modal with an **empty** input field | Does not paste/accept a URL directly; command-line URL is the other entry path | README; **omitted from DESIGN.md table** |
| `Ctrl+,` | `Ctrl` | Toggle settings panel | | README + DESIGN |
| `L` | none | Toggle playlist panel | | README + DESIGN |

There are no other app-defined global key bindings. `Alt+F4` is an OS close, not an
app binding. The speed menu rows have no OSC/global accelerator beyond `[` / `]` / `\`.

## Conflicts and gaps

- **`9` is double-bound.** `app.rs:614` pushes `Volume(-5)` and the digit loop at
  `app.rs:633-648` pushes `SeekPercent(0.9)`; both are executed in that order. README
  line 88 and `AUDIT.md` finding 15 acknowledge it. `0` is volume-up only; `1`–`8`
  are the only unambiguous percent keys.
- **Exact modifier equality.** `i.modifiers == mods` means `Ctrl+F`, `Shift+Space`,
  `Alt+M`, etc. do nothing. Extra modifiers are not ignored.
- **`Esc` is narrow.** It exits fullscreen, else closes settings, else does nothing.
  It does **not** close the playlist panel, the narrow volume popup, or a file dialog.
  It is suppressed entirely while a text field has focus. While the URL modal is
  open, `Esc` is consumed by egui's `Modal::should_close()` instead of the app layer.
- **`Ctrl+U` opens an empty box**, not a URL picker; the user must paste/type. A URL
  passed on the command line goes through `open_url_arg()` instead.
- **Seek slider keyboard edits are not committed.** `app.rs:1566-1577` sets
  `scrub` on `r.changed()` but commits via `seek_to` only on `drag_stopped()`. A
  keyboard-driven change leaves `scrub` set, which also pins the OSC open
  (`osc_visible` includes `scrub.is_some()`). `AUDIT.md` finding 15; no fix in code.
- **No shortcuts** for Open Folder, subtitles/CC, loop, volume popup, screenshot
  (`screenshot_dir` has no production caller per `AUDIT.md`), monitor selection, or
  restart. No remapping and no shortcut editor (`DESIGN.md` checklist).
- **Menu labels are not accelerators.** "Open File… (Ctrl+O)" etc. display the global
  binding; the menu itself is mouse-driven. There is no `Alt` mnemonic or `F10`
  menu-key handling in app code.
- Minor: the Playback menu speed buttons call `set_speed` but not `ui.close()`, so the
  menu stays open.

## Text-field capture behavior

`keyboard()` begins with `if ctx.egui_wants_keyboard_input() { return; }` (`app.rs:588`).
While any egui `TextEdit` has focus, **all** table shortcuts above are disabled —
including `Esc` for fullscreen/settings. Fields that trigger this:

- Settings panel: mpv path, yt-dlp path, cookies-from-browser, preferred audio/sub
  language, mpv options search, and every text-valued mpv option row.
- URL modal: the single-line URL field.
- Any future `TextEdit` added to a panel or modal.

Buttons and panels remain clickable while typing; only the global key layer is gated.

## Menu access

| Menu | Items (shortcut shown in label) |
| --- | --- |
| Media | Open File… (`Ctrl+O`), Open Folder… (**none**), Open URL… (`Ctrl+U`), Quit (`Q`) |
| Playback | Play/Pause (`Space`), Stop (`S`), Next (`PgDn`), Previous (`PgUp`), Speed ×1.1 (`]`), Speed ÷1.1 (`[`), Speed normal (`\`) |
| View | Fullscreen (`F` / `F11`), Playlist (`L`) checkbox, Settings (`Ctrl+,`) checkbox |
| Settings | All settings… (`Ctrl+,`) |

Menus are hidden in fullscreen (`titlebar` and `menubar` panels are both under
`if !self.fullscreen`). Menu items are reached by mouse only; no Alt-key access.

## Fullscreen, settings, playlist and URL modal navigation

- **Fullscreen:** `F` / `F11` / View menu / OSC button / double-click on the video
  canvas all call `toggle_fullscreen` → `ViewportCommand::Fullscreen`. `Esc` exits.
  In fullscreen the titlebar, menubar and playlist panel are hidden; the settings
  panel is **not** hidden and can overlay the video. Native-mode OSC auto-hides after
  `osc_autohide_secs` (default 2.5 s) and returns on mouse movement, hover, pause,
  scrubbing, settings, error, or no media. In mpv mode the code forces the OSC
  permanently visible (`|| mpv_mode`, `app.rs:893`) — this contradicts
  `DESIGN.md:72-75`, which claims the mpv OSC auto-hides in fullscreen.
- **Settings:** `Ctrl+,`, View ▸ Settings, or Settings ▸ All settings… toggles it.
  Close with the panel's X button, `Ctrl+,`, or `Esc` (only when no text field is
  focused). Default width 380 px, minimum 300 px; scrollable, with a text search and
  754-row virtualised mpv option table.
- **Playlist:** `L`, View ▸ Playlist, or the OSC playlist button toggles it. There is
  **no `Esc`-to-close** for the playlist. Default width 220 px, minimum 160 px.
- **URL modal (`src/url_ui.rs`):** states are `UrlInput → Loading → Quality →
  Preparing → Play/Error`. The URL field is auto-focused on open
  (`focus_pending: true`); **Enter** submits because egui's single-line `TextEdit`
  yields `lost_focus()` on Enter (`url_ui.rs:538-543`). The **Paste** button
  re-focuses the field and sends `ViewportCommand::RequestPaste`. **Cancel**,
  **Esc** (egui `Modal::should_close()`, topmost modal, no popup open), or a backdrop
  click aborts any state. The quality step uses clickable `selectable_label` rows in
  a scroll area plus **Confirm**; preselection uses the last chosen height, else
  "Best". The error step offers **Retry**/**Cancel**. Full text is truncated with
  ellipsis for display. No dedicated arrow-key/Enter navigation is implemented for
  the quality list beyond egui's default widget focus/Tab behaviour (unverified).

## Focus rules

- The video canvas uses `ui.interact(..., Sense::click())` (`app.rs:1315`): click
  toggles pause, double-click toggles fullscreen. It does not take keyboard focus,
  so shortcuts keep working during playback (`DESIGN.md` checklist).
- Mouse movement over 1 px anywhere resets the OSC auto-hide timer
  (`app.rs:1325-1327`); hovering the OSC pins it open.
- Modifier keys must match exactly, as noted above.
- The custom titlebar drag region is `Sense::click_and_drag()` with
  `ViewportCommand::StartDrag`; double-click there toggles maximize. Its icon
  buttons take click focus but are frameless/icon-only with no tooltips
  (`AUDIT.md` finding 20).

## mpv input-disabled implications

`MpvBackend::open()` (`src/mpv.rs:91-106`) launches mpv with:
`--no-config`, `--input-terminal=no`, `--input-default-bindings=no`,
`--input-vo-keyboard=no`, `--osc=no`, `--keep-open=yes`, `--force-window=no`,
`--idle=no`, `--wid=<overlay HWND>`, `--input-ipc-server=<named pipe>`.

- mpv's own key bindings, terminal input and built-in OSC are all off. Pressing
  keys while mpv plays does **not** reach mpv; the overlay HWND is click-through
  and unfocusable, so mouse/right-click also go to egui.
- All transport control is Nova → mpv over JSON IPC (`set_property`, `seek`,
  `quit`). Nova's table above is the only keyboard layer; there is no mpv key
  remapping path.
- `RESERVED` (`mpv.rs:25-46`) blocks user mpv options from overriding `wid`, IPC,
  `vo`, `gpu-context`, `osc`, `keep-open`, `idle`, `force-window`,
  `input-*`, `terminal`, `volume`, `mute`, `speed`, `pause`, `sub-visibility`,
  `loop-file`, `start`.
- Non-reserved window options are **not** blocked: `fullscreen`, `ontop`,
  `show-in-taskbar`, `title-bar`, `include`, `use-filedir-conf` can still be passed
  from the mpv options table and fight Nova's embedding/windowing (`AUDIT.md`
  finding 12). `AUDIT.md`'s claim that `pause`/`start`/`loop-file` can override Nova
  is **stale** — all three are in the current `RESERVED` list.

## Recommended future additions

1. Remove the `9` volume binding (keep `1`–`9` as percent seek, `-`/`↓` for volume
   down), resolving the only documented conflict.
2. Commit or cancel `scrub` on keyboard change / `lost_focus()` so the seek slider
   and OSC do not stick.
3. Make `Esc` close the topmost layer consistently (URL modal → settings → playlist
   → fullscreen), with an explicit text-field exception.
4. Add `Alt` menu mnemonics / `F10` menu focus; add shortcuts for Open Folder,
   subtitles, loop, volume popup, and screenshot if that setting is wired up.
5. Add accessible names/tooltips and a visible shortcut editor (both open items in
   `DESIGN.md`).
6. Update docs: add `Ctrl+U` to the `DESIGN.md` table, correct the `Esc` wording in
   `README.md`, and correct the mpv-fullscreen OSC claim in `DESIGN.md`.
7. Run the `KEY.*` live matrix — all rows are currently `NOT RUN`.

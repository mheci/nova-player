# Nova Player

A Windows-only video/audio player with a native Windows 11 GPUI interface, written in Rust.
It has two playback engines: an optional **mpv** backend and a built-in **native
FFmpeg** backend, so it can run with or without mpv installed.

This is an early, actively developed project - not a production-ready release.
See [Known limitations](#known-limitations) and
[Verification status](#verification-status) before relying on it.

**GPUI migration status:** the eframe/egui front-end has been removed. The GPUI
binary currently provides native Windows chrome, native-FFmpeg playback, video
output, core transport/volume/speed controls, sidecar subtitles and a basic
settings sheet. The mpv backend integration, playlist, full mpv-option editor
and yt-dlp URL flow still need to be ported from the former egui UI.

## What it is

- Native **GPUI 0.2** window with the real Windows 11 titlebar, controls and
  resizing (no custom caption/overlay). Video is GPU-rendered through GPUI;
  the egui/eframe front-end has been removed.
- mpv backend: launches `mpv.exe`, drives it over JSON IPC, and embeds its video
  output in a Nova-owned window. Uses mpv's decoding, hardware decoding and
  subtitle rendering.
- Native backend: Rust playback logic over FFmpeg subprocesses. Video is decoded
  to RGBA and drawn by GPUI; audio is decoded to PCM and played through rodio.
  Sidecar SRT/VTT subtitles are parsed and drawn by Nova.
- Drag & drop files or folders, command-line file arguments, resume positions,
  loop, speed, volume, keyboard shortcuts and a searchable mpv options table.
- Optional yt-dlp URL playback (Media ▸ Open URL… / `Ctrl+U`, or one HTTP(S) URL
  on the command line) with a mandatory quality prompt built from the link's
  real metadata. See [docs/YOUTUBE.md](docs/YOUTUBE.md).
- Monochrome styling with a solid floating control HUD over the video.
  The GPUI migration is in progress: the current GPUI view covers playback,
  native window chrome, core controls, subtitles and basic settings; the
  settings/URL/playlist panels are being ported from the removed egui UI.
  See [docs/DESIGN.md](docs/DESIGN.md).

## Requirements

- Windows 10 or 11, x64, with native window decorations.
- Rust 1.95+ and Cargo to build (the toolchain used here reports 1.100).
- **FFmpeg + ffprobe** for the native backend and the smoke tests. Source and
  portable runs need them on `PATH`. The Windows Setup can bundle Gyan's full
  build under `tools\`; Nova prepends that folder to its process `PATH`.
  `ffmpeg-sidecar` locates the binaries, and build scripts download nothing for
  the portable archive.
- **mpv** is optional but recommended. The Setup can bundle shinchiro's x64
  build. For source or portable runs, install it with
  `winget install shinchiro.mpv`, or set an explicit path in Settings → Backend.
  Auto-detection checks `NOVA_MPV`, the EXE's folder, `tools\`, Program Files,
  LocalAppData and `PATH`.

## Build & run

```powershell
cargo build --release
target\release\nova-player.exe [files...] [folders...]
```

Dropping a folder adds the media files inside it. Dropping an `.srt`/`.vtt`
attaches it to the current native-backend video; mpv loads matching sidecars
itself.

## Packaging

```powershell
pwsh -NoProfile -ExecutionPolicy Bypass -File tools\build.ps1
# or, to skip cargo test:
pwsh -NoProfile -ExecutionPolicy Bypass -File tools\build.ps1 -SkipTests
```

The script checks `cargo`, `rustc`, `ffmpeg`, `ffprobe` (required) and `mpv`
(optional), builds release, optionally runs `cargo test`, stages
`dist\NovaPlayer-<version>\`, creates `dist\NovaPlayer-<version>.zip` and prints
SHA256 hashes. It needs no administrator rights and makes no network calls.
It produces an **unsigned portable archive, not an installer**.

To build the Inno Setup installer:

```powershell
pwsh -NoProfile -ExecutionPolicy Bypass -File tools\build-installer.ps1
```

The installer build verifies and caches third-party tools under ignored
`vendor/`, then creates `dist\NovaPlayer-Setup-<version>.exe`. Setup can bundle
FFmpeg, mpv and yt-dlp, with exact versions, licenses and source offers under
`licenses\`. See [docs/INSTALLER.md](docs/INSTALLER.md) for cache, offline build,
licensing and default-app details. Signing and publishing remain out of scope.

## Controls

| Keys | Action |
| --- | --- |
| `Space` / `P` / `K` | Play / pause |
| `←` / `→` | Seek ±5 s (`Shift` ±1 s, `Ctrl` ±60 s) |
| `1`–`9` | Seek to 10–90 % |
| `↑` / `↓`, `9` / `0`, `-` / `=` | Volume ±5 % |
| `M` | Mute |
| `F` / `F11`, `Esc` | Fullscreen toggle / exit |
| `[` / `]`, `\` | Speed ÷1.1 / ×1.1 / reset |
| `PgUp` / `PgDn` | Previous / next track |
| `S`, `Q` | Stop, quit (quit saves resume position) |
| `Ctrl+O`, `Ctrl+U`, `Ctrl+,`, `L` | Open file, open stream URL, settings, playlist |

Click the video to pause/resume, double-click for fullscreen. Shortcuts are
ignored while typing in a text field. Note: `9` is currently bound to both
volume down and seek-to-90 % — a known keybinding overlap.

## Settings

Stored in `%APPDATA%\nova-player\settings.json`.

- **Backend**: Auto (mpv if found, otherwise native), Native, or mpv; explicit
  `mpv.exe` path. Backend changes apply to the next opened file. `yt-dlp.exe`
  (empty = auto-detect) and Cookies from browser (empty = off) configure URL
  playback; the last chosen stream height only preselects the next prompt.
- **Playback**: volume, mute, speed, hardware decoding, loop file, remember
  position, sidecar subtitles and their scale, preferred audio/subtitle language.
- **Appearance**: the GPUI window currently uses native opaque chrome; Mica /
  transparency and the old OSC auto-hide are pending a GPUI-native implementation.
- **mpv options**: the full generated table of 754 documented mpv options,
  searchable and persisted. Values are passed to mpv as launch arguments; the
  native backend applies only `hwdec`, `loop-file`, `aid`, `vid`/`audio`,
  `vf`/`af`, volume, mute and speed. Everything else is stored verbatim.
- **mpv Lua scripts** (collapsed section): add local `.lua` files, enable/disable
  or remove them, see missing/invalid states, edit `script-opts` key/value rows,
  and optionally forward unmatched keys to scripts. **Scripts run arbitrary code
  with Nova's privileges — add only files you trust; Nova never downloads scripts.**
  See [docs/MPV-SCRIPTS.md](docs/MPV-SCRIPTS.md).

## Known limitations

- The native backend uses wall-clock pacing, not mpv-grade PTS-driven A/V sync.
  It draws sidecar SRT/VTT text only; no embedded or ASS subtitle styling.
- mpv embedding is temporarily unwired in the GPUI view; the existing overlay
  implementation is retained for the backend port. The old eframe note:
  window hides child HWNDs. Window movement and DPI scaling are synced each
  frame but have only been verified on limited setups.
- mpv option edits take effect on the next opened file. Editing options while a
  file plays does not restart mpv.
- mpv Lua scripts need the mpv backend; the native FFmpeg engine has no Lua
  runtime. Script OSD is drawn on mpv's embedded video surface, not Nova's UI.
  Script bindings conflict with Nova's shortcuts (Nova wins); key forwarding is
  off by default and suppressed while typing or in menus/panels.
- Not implemented: mpv console/IPC UI, EDL, chapters, disc menus, advanced
  caption styling, key remapping, screen-reader labels, high-contrast theme,
  code signing, auto-update, and binary app-icon embedding.
- See [docs/DESIGN.md](docs/DESIGN.md) for the accessibility checklist and the
  full list of unimplemented items.

## Verification status

- `cargo test` runs unit tests plus headless native-backend smoke tests that
  generate short media with FFmpeg and exercise decode, seek, speed, probing,
  settings and error paths. The smoke tests skip silently if FFmpeg is absent.
- Two headless tests exercise a real `mpv.exe` with 1-second local media and
  `--vo=null --ao=null`: one checks seven Lua API markers, the other sends a
  `keypress F9` over IPC and checks a script binding ran. Both skip when mpv or
  ffmpeg is missing. GUI/Mica rendering and OSD stacking remain manual-check.
- The compact UI uses a floating, rounded OSC pill. Native video does not resize
  when it shows or hides; mpv keeps a constant slim bottom band so its topmost
  overlay never covers the controls.
- UI QA evidence is in [QA-REPORT.md](QA-REPORT.md) and
  `tools/qa/shots/`. Calibration passed for both backends and the settings
  panel renders; the full matrix, stress and manual drag/drop remain
  UNVERIFIED after the last repaint. Read the matrix before assuming a pass.
- URL prompts were observed live on DISPLAY2 for both backends with real yt-dlp
  metadata; starting playback was confirmed for mpv (title/duration/transport),
  but a rendered remote video frame and native playback start were not visually
  confirmed. DRM, playlists and site login are unsupported.

## Project layout

- `src/gpui_app.rs` - GPUI player view, native window, HUD, settings sheet
- `src/bin/nova-player-gpui.rs` - GPUI application entry point
- `src/playback.rs` - backend selection and uniform playback facade
- `src/mpv.rs` - mpv process, JSON IPC, discovery (optional backend)
- `src/engine.rs` - native FFmpeg engine
- `src/probe.rs` - ffprobe metadata; `src/subs.rs` - SRT/VTT parsing
- `src/settings.rs` - settings model; `src/mpv_options.rs` - generated option table
- `src/win32.rs` - native HWND/chrome helpers and mpv overlay support
- `tests/smoke.rs` — headless native decode tests
- `assets/make_icon.ps1` — reproducible icon generator
- `installer/nova.iss`, `tools/build-installer.ps1` — Windows Setup and verified vendor staging
- `docs/INSTALLER.md`, `docs/BRAND.md`, `docs/DESIGN.md`, `docs/THIRD-PARTY.md` — installer, brand, UI and dependency notes

## License

MIT. The full text is in [LICENSE](LICENSE). Third-party components and tools
keep their own licenses. The portable archive does not bundle runtime tools;
the Setup can bundle GPL FFmpeg/mpv and Unlicense yt-dlp. The complete installer
is not MIT-licensed. See [NOTICE](NOTICE),
[docs/THIRD-PARTY.md](docs/THIRD-PARTY.md) and the installed
`licenses\SOURCE-OFFER.txt`. GPL/LGPL distribution needs legal review.


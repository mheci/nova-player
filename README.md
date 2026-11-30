# Nova Player

A Windows-only video/audio player with a native Windows 11 GPUI interface, written in Rust.
It has two playback engines: an optional **mpv** backend and a built-in **native
FFmpeg** backend, so it can run with or without mpv installed.

This is an early, actively developed project - not a production-ready release.
See [Known limitations](#known-limitations) and
[Verification status](#verification-status) before relying on it.

**GPUI migration status:** the eframe/egui front-end has been removed. The GPUI
binary provides native Windows chrome, native-FFmpeg playback, video output,
transport/volume/speed controls, sidecar subtitles, M3U playlists, last-session
restore with per-file watch positions and speeds, magnet streaming through the
bundled rqbit sidecar, and a basic settings sheet. The mpv backend integration,
full mpv-option editor and yt-dlp URL flow still need to be ported.

## What it is

- Native **GPUI 0.2** window with the real Windows 11 titlebar, controls and
  resizing (no custom caption/overlay). The DWM caption is dark, uses the
  bundled app icon and is the only titlebar. Video is GPU-rendered through
  GPUI; the egui/eframe front-end has been removed.
- A native-style **Media / Playback / View / Help** menu bar, an icon-only
  transport HUD (no text buttons), a click-and-drag volume track, a
  right-hand queue panel and centred settings/help dialogs. The video is
  aspect-fit (never cropped) and the HUD stays solid.
- mpv backend: launches `mpv.exe`, drives it over JSON IPC, and embeds its video
  output in a Nova-owned window. Uses mpv's decoding, hardware decoding and
  subtitle rendering.
- Native backend: Rust playback logic over FFmpeg subprocesses. Video is decoded
  to RGBA and drawn by GPUI; audio is decoded to PCM and played through rodio.
  Sidecar SRT/VTT subtitles are parsed and drawn by Nova.
- Command-line files, `.m3u`/`.m3u8` playlists and `magnet:` links. Local HLS media
  manifests play as streams; list playlists become the queue, advance
  automatically and survive a restart with their selected index.
- Watch positions and per-file playback speeds are saved every few seconds and
  restored on the next launch. Settings ▸ Playback can disable this.
- Magnet streaming: copy a `magnet:` link and press **Torrent**, or pass the
  magnet as a command-line argument. Nova runs a loopback-only rqbit sidecar and
  feeds its HTTP stream to FFmpeg while the torrent downloads.
- Optional yt-dlp URL playback is implemented in the Rust core, but the GPUI
  URL prompt is not ported yet; see [docs/YOUTUBE.md](docs/YOUTUBE.md).
- A restrained charcoal/blue theme with Segoe UI and Segoe Fluent Icons.
  The GPUI migration is in progress: playback, native window chrome, menus,
  icon HUD, queue, settings/help, subtitles, playlists, session restore and
  magnet streaming are ported; the full settings editor and yt-dlp URL prompt
  are still pending. See [docs/DESIGN.md](docs/DESIGN.md).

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
- **rqbit** is optional and only needed for magnet streaming. The Setup can
  bundle `rqbit.exe` under `tools\`; for source runs, download the release
  binary and set `NOVA_RQBIT` (or put it on `PATH`). Torrents download under
  `%LOCALAPPDATA%\nova-player\torrents` (override with `NOVA_TORRENT_DIR`).
  `NOVA_TORRENT_PEERS` accepts comma-separated `ip:port` initial peers for
  networks where DHT/trackers are blocked.

## Build & run

```powershell
cargo build --release
target\release\nova-player.exe [files...] [playlists...] [magnet:...]
```

Use **Media -> Open file or playlist** for media and M3U files, or **Media ->
Open magnet from clipboard**. Sidecar `.srt`/`.vtt` files next to the media are
loaded automatically; mpv loads matching sidecars itself. Drag and drop is not
implemented in the GPUI shell yet.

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
FFmpeg, mpv, yt-dlp and rqbit, with exact versions, licenses and source offers under
`licenses\`. See [docs/INSTALLER.md](docs/INSTALLER.md) for cache, offline build,
licensing and default-app details. Signing remains out of scope; release
publishing is automated from version tags.

## Releasing

A stable release can be cut entirely from GitHub Actions with no local build or
tag:

1. Open **Actions -> Release -> Run workflow**.
2. Choose `bump`: `patch`, `minor` or `major` (or set an explicit `version`).
3. Set `dry_run` **off** and `draft` **off**.
4. Run it.

The workflow edits `Cargo.toml` and `Cargo.lock`, verifies the source, builds
and checksums the Setup and portable ZIP, commits `Release vX.Y.Z`, creates the
tag, pushes both, and publishes the GitHub Release. A tag push (`v*`) runs the
same verify/package/publish path; manual runs default to a safe dry run that
does not commit, tag or publish. See [docs/RELEASE.md](docs/RELEASE.md) and
[docs/CI.md](docs/CI.md).

## Controls

| Keys | Action |
| --- | --- |
| `Space` / `P` / `K` | Play / pause |
| `Left` / `Right` | Seek -5 s / +5 s (`Shift` = 1 s) |
| `Up` / `Down` | Volume +5 % / -5 % |
| `M` | Mute |
| `F` / `F11` | Fullscreen toggle |
| `N` / `PgDn` | Next playlist item (seeks +5 s for a single item) |
| `B` / `PgUp` | Previous playlist item (seeks -5 s for a single item) |
| `T` | Open the `magnet:` link currently on the clipboard |
| `O` / `Ctrl+O` | Open a media file or M3U playlist |
| `L` | Toggle the queue panel |
| `[` / `]` / `\` | Slower / faster / normal speed |
| `Ctrl+S` / `?` | Settings / keyboard shortcuts |
| `Esc` | Close a menu, dialog or the queue |
| `Q` | Quit (session and position are saved) |

Media/Torrent/Settings live in the menu bar. The HUD is icon-only: play/pause,
previous/next, mute, a click-and-drag volume track, speed, queue, settings and
fullscreen. The seek bar supports click-and-drag seeking.

## Settings

Stored in `%APPDATA%\nova-player\settings.json`.

- **Backend**: Auto (mpv if found, otherwise native), Native, or mpv; explicit
  `mpv.exe` path. Backend changes apply to the next opened file. `yt-dlp.exe`
  (empty = auto-detect) and Cookies from browser (empty = off) configure URL
  playback; the last chosen stream height only preselects the next prompt.
- **Playback**: volume, mute, speed, hardware decoding, loop file, remember
  position/session, sidecar subtitles and their scale, preferred
  audio/subtitle language. Speeds are remembered per file, and the resume
  position is stored under the file path or magnet link.
- **Appearance**: the GPUI window uses the native opaque Windows caption (dark
  DWM mode, real app icon, OS resizing/snap); Mica and the old OSC auto-hide
  are pending a GPUI-native implementation.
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
  implementation is retained for the backend port. Native GPUI chrome handles
  movement and DPI; the overlay path has only been verified on limited setups.
- mpv option edits take effect on the next opened file. Editing options while a
  file plays does not restart mpv.
- mpv Lua scripts need the mpv backend; the native FFmpeg engine has no Lua
  runtime. Script OSD is drawn on mpv's embedded video surface, not Nova's UI.
  Script bindings conflict with Nova's shortcuts (Nova wins); key forwarding is
  off by default and suppressed while typing or in menus/panels.
- Playlists support local M3U/M3U8 list files and their HTTP entries; nested
  playlists are not expanded a second time. Remote HLS playback depends on the
  FFmpeg build and the stream's codecs.
- Magnet streaming needs `rqbit.exe` and a reachable swarm. Nova has no torrent
  search, no `.torrent` file picker and no torrent download manager UI; it
  streams the largest included media file while the torrent downloads.
- Not implemented: mpv console/IPC UI, EDL, chapters, disc menus, advanced
  caption styling, key remapping, drag & drop, screen-reader labels,
  high-contrast theme, code signing, auto-update, and binary app-icon embedding.
- See [docs/DESIGN.md](docs/DESIGN.md) for the accessibility checklist and the
  full list of unimplemented items.

## Verification status

- `cargo test` runs unit tests plus headless native-backend smoke tests that
  generate short media with FFmpeg and exercise decode, seek, speed, probing,
  settings and error paths. The smoke tests skip silently if FFmpeg is absent.
- Playlist parsing has unit coverage for BOM, relative and HTTP entries and for
  rejecting an HLS media manifest as a queue. A headless two-server rqbit test
  creates a torrent, resolves its magnet from a local peer, streams the bytes
  back and compares them; it skips when `rqbit.exe` is not found.
- A GPUI regression test opens media and seeks immediately to a saved resume
  point, then checks playback keeps advancing.
- Manual DISPLAY2 checks on the release EXE confirmed: an M3U queue expanded to
  two files, the window title followed the current item, playback auto-advanced
  at EOF and stopped at the last item, the selected item and position survived
  a restart, a per-file 2x speed was restored, and a `magnet:` argument streamed
  through the rqbit sidecar with the position saved under the magnet key.
- Live UI checks on DISPLAY2 confirmed the native dark caption and icon, menu
  dropdowns above the video, icon-only HUD, animated seek/volume tracks, the
  queue panel with current-item accent, the settings modal and the empty state.
  The titlebar reads exactly `Nova Player` when no media is loaded. Menu hover
  switching is covered by a unit test.
- The tag-driven `Release` workflow cut **v0.2.0** from a manual minor bump:
  it bumped `Cargo.toml`/`Cargo.lock`, verified and packaged the bumped tree,
  committed `Release v0.2.0`, tagged it, and published
  [the stable release](https://github.com/mheci/nova-player/releases/tag/v0.2.0).
  The Setup SHA256 is `8DE2F01C...3B02B8`. A silent install produced 42 files /
  638,306,289 bytes with `tools\rqbit.exe` matching the pinned digest; the
  installed EXE streamed a magnet without `NOVA_RQBIT` and removed its rqbit
  child on close. Silent uninstall exited 0. Details:
  [docs/INSTALLER.md](docs/INSTALLER.md).
- Two headless tests exercise a real `mpv.exe` with 1-second local media and
  `--vo=null --ao=null`: one checks seven Lua API markers, the other sends a
  `keypress F9` over IPC and checks a script binding ran. Both skip when mpv or
  ffmpeg is missing.
- URL prompts were observed live on DISPLAY2 with the former egui front-end;
  the GPUI URL prompt is not ported yet, so those flows remain unverified in
  the current UI. DRM and site login are unsupported.

## Project layout

- `src/gpui_app.rs` - GPUI player view, native window, HUD, settings sheet
- `src/bin/nova-player-gpui.rs` - GPUI application entry point
- `src/playback.rs` - backend selection and uniform playback facade
- `src/mpv.rs` - mpv process, JSON IPC, discovery (optional backend)
- `src/engine.rs` - native FFmpeg engine
- `src/probe.rs` - ffprobe metadata; `src/subs.rs` - SRT/VTT parsing
- `src/settings.rs` - settings model; `src/mpv_options.rs` - generated option table
- `src/player.rs` - media list, M3U parsing, title helpers
- `src/torrent.rs` - rqbit sidecar, magnet metadata, HTTP stream URL
- `src/win32.rs` - native HWND/chrome helpers and mpv overlay support
- `tests/smoke.rs` — headless native decode tests
- `assets/make_icon.ps1` — reproducible icon generator
- `installer/nova.iss`, `tools/build-installer.ps1` - Windows Setup and verified vendor staging
- `.github/workflows/release.yml` - tag-triggered verification, package and GitHub Release
- `docs/INSTALLER.md`, `docs/RELEASE.md`, `docs/CI.md` - installer, release and CI details
- `docs/BRAND.md`, `docs/DESIGN.md`, `docs/THIRD-PARTY.md` - brand, UI and dependency notes
- `docs/HANDOVER.md` - playlist/session/torrent invariants and next steps

## License

MIT. The full text is in [LICENSE](LICENSE). Third-party components and tools
keep their own licenses. The portable archive does not bundle runtime tools;
the Setup can bundle GPL FFmpeg/mpv, Unlicense yt-dlp and Apache-2.0 rqbit. The complete installer
is not MIT-licensed. See [NOTICE](NOTICE),
[docs/THIRD-PARTY.md](docs/THIRD-PARTY.md) and the installed
`licenses\SOURCE-OFFER.txt`. GPL/LGPL distribution needs legal review.


# Roadmap: consumer playback parity

Nova’s completion bar is **consumer playback parity** across five pillars:
playback, desktop integration, library, network protocols and power tools.
This is not the whole VLC surface: disc menus, capture devices,
converter/recorder, skins, extensions, VLM and a DLNA server are excluded.
See `GLOSSARY.md` and `docs/adr/`.

## Current status

**Wired in the GPUI shell** (`src/gpui_app.rs`): the MPV playback surface
(video-only overlay, track/chapter menus, subtitle/audio delay, A-B loop,
frame-step, screenshot, media info), desktop_core argv startup and
single-instance handoff, the Win32 message bridge (open/drop/media), media keys,
repeat gating, the queue and library views backed by the SQLite library worker,
the command palette (`Ctrl+Shift+P`), the ASS overlay, tray, mini-player, SMTC,
taskbar transport, window state and the coalescing background settings/window-
state writer. The native subtitle bridge drives embedded text-track extraction,
sidecar ASS/SRT/VTT plans and active-text OSD on the native engine. Playback
supports queue/resume, speeds, sidecar SRT/VTT, M3U/HLS, magnet streaming and a
tested release pipeline. Network sources reach the shell through probe/engine/M3U
ingress (SMB/UNC, FTP/SFTP/WebDAV, RTSP/RTMP/RTP/UDP, UPnP); the dedicated
browser panels are not wired in.

**Merged but not host-wired:** the TMDB adapter and enrichment service
(`enrichment_prod`, `enrichment_service`); `LibraryWorkerEvent::ItemEnriched`
is ignored by the shell, so library UI enrichment has no effect. TVDB v4
metadata client (`metadata/tvdb`) is merged behind the provider boundary but not
wired into enrichment. The update flow (`update_check`, `update_install`,
`update_notification`, `ui_update_banner`) and background update downloader
(`updater_service`) are standalone - the About view shows update controls but
reports them as not connected. Portable data mode (`portable_mode`) resolves
`data/` paths from a marker, flag or env var, but only the standalone
health-check service consumes them; settings/database/cache/log still use
`%APPDATA%`. The first-run wizard, health/diagnostics panel, subtitle
provider/search panel, network browser panels and keybinding editor ship as
standalone modules. The keybinding editor stores overrides, but global keys are
matched by a hardcoded table, so rebinding does not drive them.

**Merged services (UI-free, not host-wired):** snapshot bundle
(`snapshot_service`) builds/validates versioned settings-session JSON with
merge/replace preview; settings backup keeps a `.bak` copy when `settings.json`
is corrupt; playback stats store (`stats_store`) persists redacted throttled
playback counters; rename executor (`rename_executor`) preflights and journaled-
rolls back `MovePlan` filesystem moves with reference-updater hooks; collection
DB adapter (`collection_db_adapter`) maps path-based collections/smart playlists
to library DB rows with transaction writes; artwork service (`artwork_service`)
facades chooser/prefetch/fetch/cache behind a host API; update downloader is the
background worker in `updater_service`. Test hardening on main includes
load-sensitive fs_watch, timeout and smoke-test fixes.

**Remaining gaps:** bitmap subtitle tracks still require mpv; native audio and
chapter menu actions still route through mpv; full native styled-ASS layout;
integration/a11y fixes not merged; end-to-end enrichment and update wiring;
portable-path consumption by the app shell; and hooking the standalone panels
into the host.

## Workstreams

| Owner | First slice | Later slice |
| --- | --- | --- |
| Lead | Roadmap, facade/IPC contract review, library foundation | Network/desktop/power tools, integration, releases |
| Hy4 Flash Free | MPV playback surface end-to-end | Library UI and advanced settings |
| HungerG | Rust ASS renderer and native engine parity groundwork | Native track/chapter/subtitle parity |

Agents work in isolated git worktrees. A slice is merged only when `cargo fmt`,
`cargo check --locked --all-targets`, `cargo clippy --locked --all-targets --
-D warnings` and the full test suite pass. The lead reviews and merges; `main`
stays releasable.

## Milestone 1: MPV playback surface

Acceptance checklist:

- video-only overlay placed over the video rectangle, with mpv input disabled
  and all commands routed through Nova;
- open local files and URLs, with transport, seek, volume, speed and resume
  parity with the native engine;
- audio and subtitle track menus, chapter list/navigation;
- embedded ASS rendered by mpv;
- subtitle and audio delay controls;
- A-B loop and frame-step;
- ask-once native fallback when mpv is missing, fails to start or exits;
- screenshot and codec/media-info actions;
- no HUD/menu/queue occlusion by the overlay;
- menu/HUD paths remain keyboard accessible.

### Headless mpv contract check

`tools/qa/mpv-surface-check.ps1` checks the mpv side of this milestone without
opening a window or using the suspended GUI automation. It validates the fixture
with ffprobe, then compares mpv audio languages, subtitle count and chapter names
with that metadata. Live mode also switches tracks, seeks every chapter, sets
and resets delay and A-B loop properties, accepts a frame step, and requires a
clean mpv exit.

```powershell
# Fixture-only validation. Requires ffprobe on PATH.
pwsh -NoProfile -ExecutionPolicy Bypass -File tools/qa/mpv-surface-check.ps1 `
  -Fixture C:\path\nova-mpv-fixture.mkv -SkipLive

# Live JSON IPC validation. Use an unused pipe, or omit -Pipe to generate one.
pwsh -NoProfile -ExecutionPolicy Bypass -File tools/qa/mpv-surface-check.ps1 `
  -Mpv C:\path\mpv.exe -Fixture C:\path\nova-mpv-fixture.mkv `
  -Pipe \\.\pipe\nova-mpv-qa
```

`tools/make-test-media.ps1` generates a matching fixture. The harness prints a
compact report and exits nonzero on a failed assertion or cleanup. It kills only
the mpv process it started.

Deferred until after this milestone: the advanced 754-option mpv/Lua editor,
crop/rotate tools, library, protocol clients, full desktop shell and native
ASS/track parity.

## Milestone 2 onwards

Parallel pillars after the MPV surface:

1. **Native parity**: Rust ASS renderer, tracks, chapters, delays and timing
   parity. HungerG owns the engine work; the lead reviews.
2. **Library**: local NFO/artwork and tags first, optional TMDB/TVDB keys,
   folder sources, metadata-rich browse/search, manual matching. Hy4 owns the
   UI; the lead owns the data model and provider boundary.
3. **Network**: SMB/UPnP client, RTSP, FTP/WebDAV, yt-dlp quality flow and HLS
   robustness.
4. **Desktop**: drag/drop, single instance, associations, SMTC/media keys,
   taskbar transport, jump lists, tray/mini-player, always-on-top, per-monitor
   fullscreen and protocol handlers.
5. **Power tools**: screenshot, delay controls, A-B/frame-step, rotate/crop/
   aspect, speed presets, media info; endpoint: no capture/converter.

Native parity and all five pillars must be green before “feature complete”.

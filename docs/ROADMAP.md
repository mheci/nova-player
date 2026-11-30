# Roadmap: consumer playback parity

Nova’s completion bar is **consumer playback parity** across five pillars:
playback, desktop integration, library, network protocols and power tools.
This is not the whole VLC surface: disc menus, capture devices,
converter/recorder, skins, extensions, VLM and a DLNA server are excluded.
See `GLOSSARY.md` and `docs/adr/`.

## Current baseline

- GPUI native-FFmpeg player with queue, resume, speeds, sidecar SRT/VTT,
  M3U/HLS, magnet streaming and a tested release pipeline.
- MPV backend, JSON IPC and overlay HWND exist but GPUI bypasses them.
- No library, protocol clients, full desktop shell or Rust ASS renderer.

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

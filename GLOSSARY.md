# Nova Player

A Windows desktop media player. The language below distinguishes playback
engines, the current session, and the scope used to judge completeness.

## Playback

**Playback engine**:
The component that decodes a media source and produces video frames and audio.
Nova has two: the MPV backend and the native engine.
_Avoid_: player, renderer, decoder (those are parts of an engine).

**MPV backend**:
The canonical playback engine: an external `mpv.exe` process driven over JSON
IPC, with its video surface embedded through a Nova-owned overlay window.
_Avoid_: mpv player, external player.

**Native engine**:
Nova's in-process FFmpeg-based playback engine. It is the fallback when mpv is
unavailable and is required to reach the same playback feature set as the MPV
backend.
_Avoid_: Rust backend, built-in player, FFmpeg backend.

**Sidecar subtitle**:
A subtitle file stored next to the media and matched by name or language
suffix. It is distinct from subtitles embedded in the container.
_Avoid_: external subtitle, subtitle file.

**Subtitle provider**:
The UI-free OpenSubtitles REST client (`subtitle_provider`) that searches for
and downloads subtitles with a caller-supplied key held only in memory. It is a
standalone module: the track menu's subtitle-search action reports that it is
not connected in the current shell.
_Avoid_: sidecar subtitle, embedded subtitle.

**Watch position**:
The per-source playback time restored on the next open. It is cleared when the
source is watched to completion.
_Avoid_: resume point, timestamp.

## Queue and session

**Queue**:
The ordered list of media entries the player is currently working through.
An entry may be a local file, a URL, or a magnet link.
_Avoid_: playlist (a file format that produces a queue), library.

**Session**:
The saved queue, selected entry, watch positions and playback settings restored
when Nova starts.
_Avoid_: state, last file.

## Scope

**Completion pillar**:
One of five feature families used to judge VLC-class parity: playback, desktop
integration, library, network protocols, and power tools. All five are in
scope for the completion milestone.
_Avoid_: area, category, feature group.

**Consumer playback parity**:
The completion bar: daily-driver VLC-class playback without disc menus, capture
devices, converter/recorder, skins, extensions, VLM or a DLNA server.
_Avoid_: full VLC parity, everything VLC does.

**MPV playback surface**:
The playback features exposed through the canonical MPV backend: track and
chapter selection, embedded ASS, subtitle/audio delay, A-B loop, frame-step and
the transport controls around them.
_Avoid_: mpv UI, mpv integration.

**Native parity**:
The native engine exposing the same playback surface as the MPV backend before
the completion milestone is declared done.
_Avoid_: fallback parity, engine equality.

**Library**:
A persistent, indexed collection of local media with metadata-rich browsing.
Sources are user folders; metadata comes from local NFO/artwork and tags, with
optional TMDB/TVDB enrichment using the user's own key.
_Avoid_: playlist, queue, file list.

**Overlay**:
The separate owned top-level window that hosts mpv’s video surface. It covers
only the video rectangle, accepts no input, and leaves menus, the HUD and the
queue to GPUI.
_Avoid_: mpv window, video child, canvas.

**Engine fallback**:
The user-visible switch from the MPV backend to the native engine when mpv is
missing, cannot start or exits. The source is reopened at the same position
after asking once.
_Avoid_: silent fallback, backend switch.

**ASS renderer**:
Nova's dependency-free styled-subtitle renderer for sidecar Advanced SubStation
Alpha files. It parses `.ass`/`.ssa` text and paints it in a GPUI overlay above
the video, instead of burning subtitles into decoded frames. Embedded ASS tracks
are still rendered by mpv; native-engine embedded-ASS parity is not yet
implemented.
_Avoid_: libass, subtitle filter, embedded ASS renderer.

**Playback utilities**:
The power-tools pillar: screenshot, subtitle/audio delay, A-B loop, frame-step,
rotate/crop/aspect, speed presets and codec/media information.
_Avoid_: tools, extras.

**Feature-complete**:
Nova meets consumer playback parity across all five completion pillars. This is
a scope commitment, not a claim that every VLC feature exists.
_Avoid_: done, finished, 1.0.

## Library and metadata

**SQLite library index / worker**:
The persistent library index at `%APPDATA%\nova-player\library.sqlite3` and the
single-owner worker that scans folder sources and serves search/browse to the
GPUI library view. Wired into the shell; playback and scanning send coalesced
updates to the worker rather than running SQL on the UI thread.
_Avoid_: settings.json, in-memory list.

**Enrichment (two meanings)**:
*Metadata enrichment* (`enrichment_service`, `enrichment_prod`) is the opt-in
online TMDB/TVDB lookup of details and artwork for library items; it is merged
but not host-wired. *Probe enrichment* (`library_worker`) is the bounded local
technical-metadata probe (codec, duration, resolution) applied to indexed
items. In both cases local metadata stays authoritative.
_Avoid_: provider sync, scanning (for probe enrichment).

## Desktop shell and services

**Command palette**:
The `Ctrl+Shift+P` searchable list of player commands. It is wired into the
GPUI shell and dispatches the same actions as the menus and keyboard bindings.
_Avoid_: command menu, quick actions.

**Health panel**:
A diagnostics view built on the standalone health-check service (vendor tools,
library, portable paths, playback config). Merged as a module, not yet wired
into the GPUI shell.
_Avoid_: settings, diagnostics logging.

**First-run wizard**:
Standalone onboarding view for initial setup. Merged as a module, not yet wired
into the GPUI shell.
_Avoid_: welcome screen, setup dialog.

**Update flow**:
Standalone modules that inspect GitHub releases, plan downloads and present
update state (`update_check`, `update_install`, `update_notification`,
`ui_update_banner`). The About dialog shows update controls, but the shell
reports them as not connected, so no automatic update is applied.
_Avoid_: auto-update, installer.

**Portable data mode**:
Path resolution that can root mutable state under `<exe dir>/data` via a
`nova-portable.ini`/`portable` marker, `--portable-data <dir>` or
`NOVA_PORTABLE_DATA`. It is modelled but not consumed by the app shell:
settings, the SQLite index, cache and logs still live in `%APPDATA%`.
_Avoid_: portable ZIP, portable install.

**Tray / mini-player / SMTC / taskbar**:
Desktop surfaces wired into the GPUI shell: the system-tray icon and menu, the
compact mini-player window, Windows System Media Transport Controls for media
keys and metadata, and taskbar transport state.
_Avoid_: notification area, system media player.

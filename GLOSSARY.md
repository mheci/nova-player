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
Nova's native styled-subtitle renderer for embedded Advanced SubStation Alpha
subtitles. It keeps subtitles in a GPUI overlay instead of burning them into
decoded video frames.
_Avoid_: libass, subtitle filter.

**Playback utilities**:
The power-tools pillar: screenshot, subtitle/audio delay, A-B loop, frame-step,
rotate/crop/aspect, speed presets and codec/media information.
_Avoid_: tools, extras.

**Feature-complete**:
Nova meets consumer playback parity across all five completion pillars. This is
a scope commitment, not a claim that every VLC feature exists.
_Avoid_: done, finished, 1.0.

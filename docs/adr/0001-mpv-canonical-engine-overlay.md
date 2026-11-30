# MPV is the canonical engine behind an external overlay

Nova needs embedded ASS subtitles, audio/subtitle track selection, chapters and
mpv-grade codec coverage. The GPUI migration left the existing `mpv.exe` + JSON
IPC + owned overlay code unwired, while the native FFmpeg engine is already
tested but would require reimplementing that machinery. We will keep MPV as an
external process and embed its video through the existing owned overlay HWND,
make it the canonical engine, and require the native engine to reach feature
parity as the fallback.

**Status:** accepted

**Considered options:**
- Link `libmpv`: tighter GPU/input integration, but adds a native C dependency,
  licensing and bundling work, and a new rendering bridge.
- Native-only: self-contained, but makes VLC-class subtitle/track/codec parity a
  from-scratch project.
- MPV-only: simplest engine story, but removes the portable fallback and the
  existing native tests.

**Consequences:**
- The overlay must handle focus, DPI, z-order and HUD input correctly.
- Every playback feature must be implemented and tested twice: once through
  MPV IPC/overlay and once in the native engine.
- mpv remains an optional external tool that the Setup can bundle; the native
  engine still runs without it.

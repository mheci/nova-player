# The native engine uses a Rust ASS renderer

MPV renders embedded ASS through libass. Reaching full native parity could burn
ASS into frames with FFmpeg’s libass filter, but that mixes subtitles into the
video surface and gives Nova no independent control over styling, track changes
or overlay compositing. We will build a Rust ASS renderer for the native engine
so subtitles remain a Nova overlay and the native/HUD model stays consistent.

**Status:** accepted

**Considered options:**
- FFmpeg `subtitles`/libass filter: fast, styled output, but burned into video
  frames and tied to an FFmpeg restart for every track/delay change.
- Text-only native subtitles: cheap, but violates the full native parity
  decision.

## Implementation status

The Rust ASS renderer is wired into the GPUI shell as a presentation-only
overlay, but it currently handles sidecar/external `.ass`/`.ssa` files only;
embedded ASS tracks remain rendered by mpv and native-engine embedded-ASS
parity is outstanding.

**Consequences:**
- The renderer must cover ASS layout, fonts/fallback, styling, positioning,
  karaoke/effects and timing; this is a substantial subsystem with golden-image
  tests.
- Fonts come from the Windows font stack; no font files are redistributed.
- Native sidecar SRT/VTT and embedded ASS share one subtitle timeline and one
  GPUI overlay.

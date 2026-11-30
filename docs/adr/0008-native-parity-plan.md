# Native parity is built around extracted subtitles and a PTS/audio clock

The native engine currently pipes timestamp-free rawvideo/f32le and uses
wall-clock pacing, so it cannot reach mpv’s track, subtitle and timing parity by
UI work alone. The native plan is: probe chapters and dispositions; switch audio
tracks by restarting with the absolute stream index; extract embedded subtitle
tracks to a cached asset for the Rust subtitle renderer; implement delays and
A-B loop as timeline/overlay operations; and replace wall-clock pacing with
PTS-bearing decoding plus a played-sample audio master before claiming timing
parity.

**Status:** accepted

**Consequences:**
- Embedded bitmap subtitles are rejected explicitly; ASS is handled by the Rust
  renderer (ADR 0003).
- Track changes can restart the affected pipeline and must preserve position,
  generation isolation and queued-audio cleanup.
- Frame-step and VFR behavior depend on PTS; they are not claimed complete until
  mixed-frame-rate fixtures pass.
- Network subtitle extraction must bound output and reuse renewed headers/
  redaction rules.

# nova-subtitle

Pure-Rust subtitle parsing and rasterization spike for Nova Player. It proves
that SRT and ASS/SSA cues can become RGBA bitmaps without libass, mpv, FFmpeg
or any C text stack.

## Stack

Versions checked against docs.rs/crates.io on 2026-12-03:

| Crate | Version | Role |
| --- | --- | --- |
| `cosmic-text` | 0.19.0 | shaping (harfrust), line layout, font fallback |
| `swash` | 0.2.10 (via cosmic-text) | glyph outline rasterization to alpha masks |
| `fontdb` | 0.23.0 (via cosmic-text) | system font discovery; `fontconfig` feature is off |
| `png` | 0.18.1 | RGBA PNG encoding |

`fontdb` is pinned to 0.23 because cosmic-text 0.19 re-exports that version;
the direct `fs` feature enables system font scanning without the C fontconfig
library. The newer fontdb 0.24 is not used by cosmic-text 0.19 yet.

## Covered

Parsing:

- SRT: BOM, LF/CRLF, optional cue indexes, `,` or `.` milliseconds, extra SRT
  position fields, multi-line cue text, overlapping cues, parse errors with
  line numbers. Time lookup is `start <= t < end`.
- ASS/SSA: `[Script Info]` (`ScriptType`, `PlayResX/Y`), `[V4+ Styles]` and
  `[V4 Styles]` style tables driven by their `Format:` lines, `[Events]`
  `Dialogue:` lines, layer/marked, start/end (centiseconds), style name,
  event margins, and text containing commas.
- Style fields: font name, size, primary/secondary/outline/back colours, bold,
  italic, underline, strikeout, outline width, shadow, numpad alignment,
  left/right/vertical margins. ASS `AABBGGRR` colours are converted to RGBA
  (inverted alpha). Unknown event styles fall back to `Default`.
- Inline tags: `\b`, `\i`, `\u`, `\s`, `\c`/`\1c`, `\fs`, `\an`, `\pos`,
  `\r` (event style or a named style's colours/weight/size), `\N`, `\n`, `\h`.
  Unsupported tags are ignored rather than treated as text.

Rendering:

- System fonts only; no committed font. A style font that is not installed
  falls back to the generic sans-serif family.
- Word wrap within the style/event margins, alignment from style or `\an`,
  absolute placement from `\pos`, and scaling from `PlayRes` to the requested
  canvas size.
- Glyph alpha masks composited into a straight-alpha RGBA canvas. Outline and
  shadow are approximated by stamping the same mask at offsets (no path
  stroking). Colour glyphs are copied as RGBA; `SubpixelMask` glyphs are
  skipped.
- Overlapping events are composited in ascending layer order.

## Not covered (named gaps)

- Karaoke (`\k`, `\kf`, `\ko`) and anything time-varying.
- Transforms, fades and animation (`\t`, `\fad`, `\fade`, `\move`).
- Clipping and vector graphics (`\clip`, `\iclip`, `\p`, `\org`).
- Rotation/scale/spacing/blur/border tags (`\frz`, `\fscx`, `\fscy`, `\fsp`,
  `\blur`, `\bord`, `\shad`, `\be`, `\alpha`).
- Secondary/outline/back colour overrides (`\2c`, `\3c`, `\4c`), font-name
  changes via `\rStyle` (the named style's colour/weight/size is applied, not
  its font name), and `\q`/wrap-style quirks.
- Underline and strikeout are parsed and passed to cosmic-text attributes, but
  this spike's manual glyph blitter does not draw the decoration lines.
- SRT HTML tags (`<i>`, `<b>`, `<font>`) are treated as literal text; SRT
  position fields are ignored.
- No true outline stroking, no font hinting configuration, no glyph cache
  reuse across frames and no performance benchmark. Layout is rebuilt per cue
  per frame.
- Complex script shaping relies on cosmic-text/harfrust but is not validated
  here; results depend on installed fonts.

## Run the probe

From the workspace root:

```text
cargo run -p nova-subtitle --bin subtitle_probe
```

This parses `fixtures/basic.srt` and `fixtures/advanced.ass`, prints the active
cues at several timestamps, and writes:

- `target/subtitle-probe/srt-1.5s.png` at 1920x1080
- `target/subtitle-probe/ass-2.2s.png` (overlapping cues) at 1920x1080
- `target/subtitle-probe/ass-4.8s.png` (inline tags) at 1920x1080

An output directory can be passed as the first argument:

```text
cargo run -p nova-subtitle --bin subtitle_probe -- target/subtitle-probe
```

## Library use

```rust
use nova_subtitle::{parse_auto, RenderOptions, Renderer};

let track = parse_auto(std::fs::read_to_string("movie.ass")?)?;
let mut renderer = Renderer::new();
let bitmap = renderer
    .render_track_at(&track, 12.5, 1920, 1080, &RenderOptions::default())
    .expect("valid canvas");
bitmap.write_png("frame.png")?;
```

## Tests

```text
cargo test -p nova-subtitle
cargo clippy -p nova-subtitle --all-targets -- -D warnings
```

Tests cover time lookup and boundaries, overlapping events, SRT/ASS parse
errors, style inheritance and fallback, empty style tables, inline tag parsing,
multi-byte text around tag boundaries, canvas-size overflow, out-of-bounds
pixel reads, bitmap dimensions, alpha coverage and content bounds, `\pos`/`\an`
placement, colour output, translucent shadows, clipping, and malformed input
without panics. Rendering assertions check painted-pixel counts and bounds
rather than exact glyph shapes, because system fonts differ between machines.

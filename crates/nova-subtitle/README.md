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

- System fonts only; no committed font. An ASS comma-separated font list is
  checked case-insensitively (including prefix/postscript names); the first
  installed family wins, then the generic sans-serif family. cosmic-text still
  falls back per glyph when a chosen family lacks a codepoint.
- Word wrap within the style/event margins, alignment from style or `\an`,
  absolute placement from `\pos`, and scaling from `PlayRes` to the requested
  canvas size. Non-positioned cues are clamped inside the canvas; `\pos`
  anchors are left free to go offscreen as ASS specifies.
- Glyph alpha masks composited into a straight-alpha RGBA canvas. The outline
  is a true disc-dilated coverage mask (max filter, not repeated stamping);
  shadow is that silhouette offset down/right. Layers composite shadow, then
  outline, then fill, so overlaps do not double-darken edges.
- Underline and strikeout are drawn from cosmic-text's font decoration metrics
  (per span), not just set as attributes.
- GPU path: `GlyphAtlas` packs body and outline coverage masks into one RGBA8
  texture (white RGB, coverage in alpha, 1px gutters, UVs and a generation
  counter). `Renderer::atlas_frame` / `atlas_track_at` return tinted glyph and
  decoration draw commands in canvas pixels without allocating a full RGBA
  frame. The atlas is reused across frames and repacks itself when full.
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
- SRT HTML tags (`<i>`, `<b>`, `<font>`) are treated as literal text; SRT
  position fields are ignored.
- Font hinting configuration and vector path stroking (real pen strokes with
  join styles) are not exposed; the outline is a pixel-space disc dilation.
- `SubpixelMask` glyphs are skipped; colour glyphs are reduced to their alpha
  and tinted, losing the embedded palette.
- An atlas full of unique glyphs clears and repacks on demand; the GPU client
  must re-upload whenever `generation()` changes. There is no LRU eviction.
- Simultaneous cues at the same anchor still overlap; layers only control draw
  order, there is no collision avoidance.
- Layout is still rebuilt per cue per frame (glyph raster masks and atlas
  entries are cached). A loose 8-frame/1080p timing test guards regressions.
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
- `target/subtitle-probe/srt-1.5s-4k.png` at 3840x2160
- `target/subtitle-probe/glyph-atlas.png` (packed RGBA atlas)
- `target/subtitle-probe/glyph-atlas-preview.png` (visible coverage preview)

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

For GPU compositing, skip the full-canvas bitmap and upload the atlas once per
`generation()` change:

```rust
let frame = renderer
    .atlas_track_at(&track, 12.5, 1920, 1080)
    .expect("valid canvas");
for glyph in &frame.glyphs {
    let (u0, v0, u1, v1) = glyph.body.uv(renderer.atlas().size());
    // Draw a quad at (glyph.x + glyph.body.offset_x, glyph.y + glyph.body.offset_y)
    // tinted with glyph.colour; repeat for `glyph.outline` and the shadow
    // displaced by (glyph.shadow_dx, glyph.shadow_dy).
}
let pixels = renderer.atlas().rgba(); // RGBA8 upload
```

## Tests

```text
cargo test -p nova-subtitle
cargo clippy -p nova-subtitle --all-targets -- -D warnings
```

Tests cover time lookup and boundaries, overlapping events, SRT/ASS parse
errors, style inheritance and fallback (including decorations/colours/geometry),
empty style tables, inline tag parsing, multi-byte text around tag boundaries,
canvas-size overflow, out-of-bounds pixel reads, bitmap dimensions, alpha
coverage and content bounds, `\pos`/`\an` placement, colour output, outline,
underline/strikeout, translucent shadows, clipping, 1080p/4K rendering, atlas
packing/UVs/cache reuse, PNG output, an 8-frame timing budget, and malformed
input without panics. Rendering assertions check painted-pixel counts and bounds
rather than exact glyph shapes, because system fonts differ between machines.

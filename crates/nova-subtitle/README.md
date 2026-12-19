# nova-subtitle

Pure-Rust subtitle parsing, PGS bitmap decoding, rasterization and GPU-ready
compositing engine for Nova Player (no libass, mpv, FFmpeg or C text stack).

## Stack

Versions checked against docs.rs/crates.io on 2026-12-03:

| Crate | Version | Role |
| --- | --- | --- |
| `cosmic-text` | 0.19.0 | shaping (harfrust), line layout, font fallback, decoration metrics |
| `swash` | 0.2.10 (via cosmic-text) | glyph outline rasterization to alpha masks |
| `fontdb` | 0.23.0 (via cosmic-text) | system font discovery; `fontconfig` feature is off |
| `png` | 0.18.1 | RGBA PNG encoding |

`fontdb` is pinned to 0.23 because cosmic-text 0.19 re-exports that version;
the direct `fs` feature enables system font scanning without the C fontconfig
library.

## Covered

Parsing:

- SRT & WebVTT: BOM, LF/CRLF, optional cue indexes, `,` or `.` milliseconds,
  extra cue settings/position fields, multi-line cue text, overlapping cues,
  parse errors with line numbers. Time lookup is `start <= t < end`.
- ASS/SSA: `[Script Info]` (`ScriptType`, `PlayResX/Y`), `[V4+ Styles]` and
  `[V4 Styles]` style tables driven by their `Format:` lines, `[Events]`
  `Dialogue:` lines, layer/marked, start/end (centiseconds), style name,
  event margins, and text containing commas.
- Blu-ray PGS (`.sup`): `PCS`/`WDS`/`PDS`/`ODS`/`END` RLE bitmap decoding.
- Inline ASS override tags: `\an`, `\a`, `\pos`, `\move`, `\fn`, `\fs`, `\b`,
  `\i`, `\u`, `\s`, `\1c`–`\4c`, `\alpha`/`\1a`–`\4a`, `\bord`/`\xbord`/`\ybord`,
  `\shad`/`\xshad`/`\yshad`, `\blur`/`\be`, `\fad`/`\fade`, `\t(...)`,
  `\k`/`\kf`/`\ko`, `\clip`/`\iclip`, `\p` vector drawings, `\r`, `\N`, `\n`, `\h`.

Rendering & GPU compositing:

- System fonts only; no committed font. ASS comma-separated font lists are
  matched Unicode case-insensitively across exact family names, PostScript
  names and family prefixes, returning the matched face's canonical family name
  before falling back to generic sans-serif. `cosmic-text` then falls back per
  missing glyph.
- Word/glyph wrap within style/event margins, alignment from style or `\an`,
  absolute placement from `\pos`/`\move`, and scaling from `PlayRes` to the
  target canvas. Unpositioned cues wrap long tokens and clamp/clip inside the
  canvas; positioned cues may go offscreen as ASS specifies.
- True dilated exterior-ring outline masks (`silhouette - body`) and soft/full
  silhouette drop shadows composited shadow -> outline -> fill so edges never
  double-darken and translucent primary fills never tint their interiors with
  outline colour.
- Underline and strikeout drawn from `cosmic-text` font decoration metrics.
- Two GPU paths:
  - Per-glyph `GlyphAtlas` (`Renderer::atlas_frame` / `atlas_track_at`): packs
    body, exterior-ring outline, and shadow silhouette coverage masks into one
    RGBA8 texture (white RGB, coverage in alpha, 1px gutters, UVs, generation
    counter) and emits canvas-clipped `AtlasFrame::commands` (`AtlasCommand`)
    preserving unified cross-layer glyph/decoration draw order without
    allocating a full-canvas RGBA frame. Mid-frame overflows clear/grow up to
    `MAX_ATLAS_SIZE` and rebuild the frame cleanly.
  - Cue-bitmap `SubtitleCompositor` (`SubtitleAtlasFrame`): dual-subtitle
    (primary + secondary) shelf-packed RGBA8 overlay compositor used by
    `nova-gpu-player`.

## Remaining gaps

- Outline is pixel-space morphological dilation rather than vector path stroking
  with join styles.
- On the per-glyph `GlyphAtlas` path, `SubpixelMask` glyphs are skipped and
  colour glyphs are reduced to alpha and tinted; `GlyphAtlas` uses
  clear/grow-and-repack rather than LRU eviction.
- Simultaneous cues at the same anchor overlap in layer order without automatic
  vertical collision shifting.
- Rotation/shear/spacing tags (`\frz`, `\frx`, `\fry`, `\fax`, `\fay`, `\fsp`)
  and complex script reference renderings are not yet validated.

## Run the probe

From the workspace root:

```text
cargo run -p nova-subtitle --bin subtitle_probe -- target/subtitle-probe
```

Writes:

- `target/subtitle-probe/srt-1.5s.png` at 1920x1080
- `target/subtitle-probe/ass-2.2s.png` (overlapping cues) at 1920x1080
- `target/subtitle-probe/ass-4.8s.png` (inline tags) at 1920x1080
- `target/subtitle-probe/srt-1.5s-4k.png` at 3840x2160
- `target/subtitle-probe/glyph-atlas.png` (packed RGBA glyph atlas)
- `target/subtitle-probe/glyph-atlas-preview.png` (visible coverage preview)

## Library use

```rust
use nova_subtitle::{parse_auto, AtlasCommand, RenderOptions, Renderer};

let track = parse_auto(&std::fs::read_to_string("movie.ass")?)?;
let mut renderer = Renderer::new();
let bitmap = renderer
    .render_track_at(&track, 12.5, 1920, 1080, &RenderOptions::default())
    .expect("valid canvas");
bitmap.write_png("frame.png")?;

let frame = renderer
    .atlas_track_at(&track, 12.5, 1920, 1080)
    .expect("valid canvas");
for cmd in &frame.commands {
    match cmd {
        AtlasCommand::Glyph(glyph) => {
            let (_u0, _v0, _u1, _v1) = glyph.body.uv(renderer.atlas().size());
        }
        AtlasCommand::Decoration(_rect) => {}
    }
}
let _pixels = renderer.atlas().rgba();
```

//! Text layout and rasterization with cosmic-text + swash.
//!
//! No libass, mpv, FFmpeg or C text stack is involved: shaping, font matching
//! and glyph rasterization all run in pure Rust. Layout is shared by the CPU
//! blitter and the GPU atlas path so both see identical positions and colours.

use cosmic_text::{
    render_decoration, Attrs, Buffer, CacheKey, Color, Family, FontSystem, Metrics, PhysicalGlyph,
    Renderer as DecorationRenderer, Shaping, Style as FontStyle, SwashCache, SwashImage,
    UnderlineStyle, Weight, Wrap,
};

use crate::atlas::{glyph_masks, AtlasDecoration, AtlasFrame, AtlasGlyph, AtlasKey, GlyphAtlas};
use crate::bitmap::Bitmap;
use crate::model::{Event, HorizontalAlignment, Rgba, SubtitleFormat, Track, VerticalAlignment};
use crate::tags::{parse_ass_text, StyledText};

/// Canvas options for one render call.
#[derive(Clone, Copy, Debug, Default)]
pub struct RenderOptions {
    /// Fill colour before drawing. `None` keeps a transparent canvas.
    pub background: Option<Rgba>,
}

/// Owns the system font database, glyph cache and GPU atlas. Create once, reuse.
pub struct Renderer {
    font_system: FontSystem,
    cache: SwashCache,
    atlas: GlyphAtlas,
}

impl Default for Renderer {
    fn default() -> Self {
        Self::new()
    }
}

impl Renderer {
    pub fn new() -> Self {
        Self {
            font_system: FontSystem::new(),
            cache: SwashCache::new(),
            atlas: GlyphAtlas::default(),
        }
    }

    /// Packed RGBA glyph masks. Upload when `generation()` changes.
    pub fn atlas(&self) -> &GlyphAtlas {
        &self.atlas
    }

    /// Drop all atlas entries (the next frame repacks them).
    pub fn clear_atlas(&mut self) {
        self.atlas.clear();
    }

    /// Render every cue active at `seconds` into a new bitmap.
    ///
    /// Returns `None` when the canvas size overflows or cannot be allocated.
    pub fn render_track_at(
        &mut self,
        track: &Track,
        seconds: f64,
        width: u32,
        height: u32,
        options: &RenderOptions,
    ) -> Option<Bitmap> {
        let mut bitmap = Bitmap::new(
            width,
            height,
            options.background.unwrap_or(Rgba::TRANSPARENT),
        )?;
        for event in track.active_at(seconds) {
            self.draw_event(&mut bitmap, track, event);
        }
        Some(bitmap)
    }

    /// Render one cue into a new bitmap.
    ///
    /// Returns `None` when the canvas size overflows or cannot be allocated.
    pub fn render_event(
        &mut self,
        track: &Track,
        event: &Event,
        width: u32,
        height: u32,
        options: &RenderOptions,
    ) -> Option<Bitmap> {
        let mut bitmap = Bitmap::new(
            width,
            height,
            options.background.unwrap_or(Rgba::TRANSPARENT),
        )?;
        self.draw_event(&mut bitmap, track, event);
        Some(bitmap)
    }

    /// GPU draw commands for every active cue, with glyph masks baked into
    /// [`Self::atlas`]. No full-canvas RGBA buffer is allocated.
    pub fn atlas_track_at(
        &mut self,
        track: &Track,
        seconds: f64,
        width: u32,
        height: u32,
    ) -> Option<AtlasFrame> {
        let mut frame = AtlasFrame::default();
        for event in track.active_at(seconds) {
            self.append_atlas_frame(track, event, width, height, &mut frame);
        }
        Some(frame)
    }

    /// GPU draw commands for one cue.
    pub fn atlas_frame(
        &mut self,
        track: &Track,
        event: &Event,
        width: u32,
        height: u32,
    ) -> Option<AtlasFrame> {
        let mut frame = AtlasFrame::default();
        self.append_atlas_frame(track, event, width, height, &mut frame);
        Some(frame)
    }

    fn draw_event(&mut self, bitmap: &mut Bitmap, track: &Track, event: &Event) {
        let Self {
            font_system,
            cache,
            atlas: _,
        } = self;
        let (width, height) = (bitmap.width, bitmap.height);
        let mut sink = BitmapSink { bitmap };
        layout(font_system, cache, track, event, width, height, &mut sink);
    }

    fn append_atlas_frame(
        &mut self,
        track: &Track,
        event: &Event,
        width: u32,
        height: u32,
        frame: &mut AtlasFrame,
    ) {
        let Self {
            font_system,
            cache,
            atlas,
        } = self;
        let mut sink = AtlasSink { atlas, frame };
        layout(font_system, cache, track, event, width, height, &mut sink);
    }
}

/// Resolved family names and glyph positions for one cue.
struct GlyphDraw<'a> {
    image: &'a SwashImage,
    key: CacheKey,
    outline: u16,
    origin_x: i32,
    origin_y: i32,
    shadow_dx: i32,
    shadow_dy: i32,
    colour: Rgba,
    outline_colour: Rgba,
    shadow_colour: Rgba,
}

trait GlyphSink {
    fn glyph(&mut self, draw: GlyphDraw<'_>);
    fn decoration(&mut self, x: i32, y: i32, width: u32, height: u32, colour: Rgba);
}

/// Shared layout: produces glyph and decoration commands for both sinks.
fn layout(
    font_system: &mut FontSystem,
    cache: &mut SwashCache,
    track: &Track,
    event: &Event,
    width: u32,
    height: u32,
    sink: &mut dyn GlyphSink,
) {
    let style = track.style_for(event);
    let parsed = match track.format() {
        SubtitleFormat::Srt => StyledText::plain(&event.text),
        SubtitleFormat::Ass => parse_ass_text(&event.text, style, track.styles()),
    };
    if parsed.spans.iter().all(|span| span.text.is_empty()) {
        return;
    }

    let canvas_width = width as f32;
    let canvas_height = height as f32;
    let (play_res_x, play_res_y) = track.play_res();
    let scale_x = canvas_width / play_res_x.max(1.0);
    let scale_y = canvas_height / play_res_y.max(1.0);
    let size_scale = scale_y;

    let base_size = (style.font_size * size_scale).max(1.0);
    let margin_l = event.margin_l.unwrap_or(style.margin_l) * scale_x;
    let margin_r = event.margin_r.unwrap_or(style.margin_r) * scale_x;
    let margin_v = event.margin_v.unwrap_or(style.margin_v) * size_scale;

    let family = if track.format() == SubtitleFormat::Srt || style.font_name.trim().is_empty() {
        Family::SansSerif
    } else {
        resolve_family(font_system, &style.font_name)
    };

    let base_attrs = Attrs::new().family(family);
    let spans: Vec<(&str, Attrs)> = parsed
        .spans
        .iter()
        .filter(|span| !span.text.is_empty())
        .map(|span| {
            let colour = span.colour.unwrap_or(style.primary_colour);
            let bold = span.bold.unwrap_or(style.bold);
            let italic = span.italic.unwrap_or(style.italic);
            let underline = span.underline.unwrap_or(style.underline);
            let strikeout = span.strikeout.unwrap_or(style.strikeout);
            let font_size = (span.font_size.unwrap_or(style.font_size) * size_scale).max(1.0);

            let mut attrs = Attrs::new()
                .family(family)
                .color(to_cosmic(colour))
                .weight(if bold { Weight::BOLD } else { Weight::NORMAL })
                .style(if italic {
                    FontStyle::Italic
                } else {
                    FontStyle::Normal
                })
                .metrics(Metrics::new(font_size, font_size * 1.2));
            if underline {
                attrs = attrs.underline(UnderlineStyle::Single);
            }
            if strikeout {
                attrs = attrs.strikethrough();
            }
            (span.text.as_str(), attrs)
        })
        .collect();
    if spans.is_empty() {
        return;
    }

    let max_width = (canvas_width - margin_l - margin_r).max(1.0);
    let metrics = Metrics::new(base_size, base_size * 1.2);
    let mut buffer = Buffer::new(font_system, metrics);
    buffer.set_size(Some(max_width), None);
    buffer.set_wrap(Wrap::Word);
    buffer.set_rich_text(spans, &base_attrs, Shaping::Advanced, None);
    buffer.shape_until_scroll(font_system, false);

    let mut max_line_width = 0.0f32;
    for run in buffer.layout_runs() {
        max_line_width = max_line_width.max(run.line_w);
    }
    if max_line_width <= 0.0 {
        return;
    }
    let block_height = buffer
        .layout_runs()
        .last()
        .map(|run| run.line_top + run.line_height)
        .unwrap_or(base_size * 1.2);

    let alignment = parsed.alignment.unwrap_or(style.alignment);
    let horizontal = alignment.horizontal();
    let vertical = alignment.vertical();

    let positioned = parsed.position;
    let (block_x, block_y, block_width) = if let Some((x, y)) = positioned {
        let x = x * scale_x;
        let y = y * scale_y;
        let block_width = max_line_width;
        let block_x = match horizontal {
            HorizontalAlignment::Left => x,
            HorizontalAlignment::Center => x - block_width / 2.0,
            HorizontalAlignment::Right => x - block_width,
        };
        let block_y = match vertical {
            VerticalAlignment::Top => y,
            VerticalAlignment::Middle => y - block_height / 2.0,
            VerticalAlignment::Bottom => y - block_height,
        };
        (block_x, block_y, block_width)
    } else {
        let block_x = margin_l;
        let block_y = match vertical {
            VerticalAlignment::Top => margin_v,
            VerticalAlignment::Middle => (canvas_height - block_height) / 2.0,
            VerticalAlignment::Bottom => canvas_height - margin_v - block_height,
        };
        (block_x, block_y, max_width)
    };
    // ASS allows offscreen `\pos`; ordinary cues must stay inside the canvas.
    let (block_x, block_y) = if positioned.is_some() {
        (block_x, block_y)
    } else {
        (
            block_x.clamp(0.0, (canvas_width - max_line_width).max(0.0)),
            block_y.clamp(0.0, (canvas_height - block_height).max(0.0)),
        )
    };

    let outline = (style.outline * size_scale).round().clamp(0.0, 8.0) as u16;
    let shadow = (style.shadow * size_scale).round().clamp(0.0, 16.0) as i32;
    let default_colour = to_cosmic(style.primary_colour);

    for run in buffer.layout_runs() {
        let line_x = block_x
            + match horizontal {
                HorizontalAlignment::Left => 0.0,
                HorizontalAlignment::Center => (block_width - run.line_w) / 2.0,
                HorizontalAlignment::Right => block_width - run.line_w,
            };
        for glyph in run.glyphs {
            let physical = glyph.physical((0.0, run.line_y), 1.0);
            let colour = glyph
                .color_opt
                .map(from_cosmic)
                .unwrap_or(style.primary_colour);
            let Some(image) = cache.get_image(font_system, physical.cache_key).as_ref() else {
                continue;
            };
            sink.glyph(GlyphDraw {
                image,
                key: physical.cache_key,
                outline,
                origin_x: line_x.round() as i32 + physical.x,
                origin_y: block_y.round() as i32 + physical.y,
                shadow_dx: shadow,
                shadow_dy: shadow,
                colour,
                outline_colour: style.outline_colour,
                shadow_colour: style.back_colour,
            });
        }

        // cosmic-text computes decoration positions from the font's own metrics.
        let mut adapter = DecorationAdapter {
            sink,
            x: line_x.round() as i32,
            y: block_y.round() as i32,
        };
        render_decoration(&mut adapter, &run, default_colour);
    }
}

struct DecorationAdapter<'a> {
    sink: &'a mut dyn GlyphSink,
    x: i32,
    y: i32,
}

impl DecorationRenderer for DecorationAdapter<'_> {
    fn rectangle(&mut self, x: i32, y: i32, width: u32, height: u32, colour: Color) {
        self.sink
            .decoration(self.x + x, self.y + y, width, height, from_cosmic(colour));
    }

    fn glyph(&mut self, _: PhysicalGlyph, _: Color) {}
}

/// CPU source-over blitter: shadow, outline, then fill.
struct BitmapSink<'a> {
    bitmap: &'a mut Bitmap,
}

impl GlyphSink for BitmapSink<'_> {
    fn glyph(&mut self, draw: GlyphDraw<'_>) {
        let Some(masks) = glyph_masks(draw.image, draw.outline) else {
            return;
        };
        if (draw.shadow_dx != 0 || draw.shadow_dy != 0) && draw.shadow_colour.a > 0 {
            let (offset_x, offset_y, width, mask) = if masks.has_outline() {
                (
                    masks.outline_offset_x,
                    masks.outline_offset_y,
                    masks.outline_width,
                    &masks.outline,
                )
            } else {
                (
                    masks.body_offset_x,
                    masks.body_offset_y,
                    masks.width,
                    &masks.body,
                )
            };
            blit_mask(
                self.bitmap,
                mask,
                width,
                draw.origin_x + offset_x + draw.shadow_dx,
                draw.origin_y + offset_y + draw.shadow_dy,
                draw.shadow_colour,
            );
        }
        if masks.has_outline() && draw.outline_colour.a > 0 {
            blit_mask(
                self.bitmap,
                &masks.outline,
                masks.outline_width,
                draw.origin_x + masks.outline_offset_x,
                draw.origin_y + masks.outline_offset_y,
                draw.outline_colour,
            );
        }
        blit_mask(
            self.bitmap,
            &masks.body,
            masks.width,
            draw.origin_x + masks.body_offset_x,
            draw.origin_y + masks.body_offset_y,
            draw.colour,
        );
    }

    fn decoration(&mut self, x: i32, y: i32, width: u32, height: u32, colour: Rgba) {
        for row in 0..height {
            for column in 0..width {
                self.bitmap.blend(x + column as i32, y + row as i32, colour);
            }
        }
    }
}

/// GPU path: bake masks into the atlas once, emit tinted draw commands.
struct AtlasSink<'a> {
    atlas: &'a mut GlyphAtlas,
    frame: &'a mut AtlasFrame,
}

impl GlyphSink for AtlasSink<'_> {
    fn glyph(&mut self, draw: GlyphDraw<'_>) {
        let key = AtlasKey::new(draw.key, draw.outline);
        let Some(packed) = self.atlas.insert(key, draw.image, draw.outline) else {
            return;
        };
        self.frame.glyphs.push(AtlasGlyph {
            body: packed.body,
            outline: packed.outline,
            x: draw.origin_x,
            y: draw.origin_y,
            shadow_dx: draw.shadow_dx,
            shadow_dy: draw.shadow_dy,
            colour: draw.colour,
            outline_colour: draw.outline_colour,
            shadow_colour: draw.shadow_colour,
        });
    }

    fn decoration(&mut self, x: i32, y: i32, width: u32, height: u32, colour: Rgba) {
        self.frame.decorations.push(AtlasDecoration {
            x,
            y,
            width,
            height,
            colour,
        });
    }
}

/// Pick the first installed family from an ASS comma list, or the generic
/// sans-serif family. cosmic-text then falls back per missing glyph.
fn resolve_family<'a>(font_system: &FontSystem, requested: &'a str) -> Family<'a> {
    let db = font_system.db();
    for name in requested
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        let lower = name.to_ascii_lowercase();
        let available = db.faces().any(|face| {
            face.families.iter().any(|(family, _)| {
                let family = family.to_ascii_lowercase();
                family == lower || family.starts_with(&lower)
            }) || face.post_script_name.eq_ignore_ascii_case(name)
        });
        if available {
            return Family::Name(name);
        }
    }
    Family::SansSerif
}

fn to_cosmic(colour: Rgba) -> Color {
    Color::rgba(colour.r, colour.g, colour.b, colour.a)
}

fn from_cosmic(colour: Color) -> Rgba {
    let [r, g, b, a] = colour.as_rgba();
    Rgba::with_alpha(r, g, b, a)
}

fn blit_mask(bitmap: &mut Bitmap, mask: &[u8], width: u32, x: i32, y: i32, colour: Rgba) {
    if width == 0 || colour.a == 0 {
        return;
    }
    let stride = width as usize;
    for (index, &coverage) in mask.iter().enumerate() {
        if coverage == 0 {
            continue;
        }
        bitmap.blend(
            x + (index % stride) as i32,
            y + (index / stride) as i32,
            Rgba {
                a: (coverage as u16 * colour.a as u16 / 255) as u8,
                ..colour
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn family_resolution_accepts_a_comma_list() {
        let font_system = FontSystem::new();
        let family = resolve_family(&font_system, "No Such Font, Arial, sans-serif");
        match family {
            Family::Name(name) => assert_ne!(name, "No Such Font"),
            Family::SansSerif => {}
            _ => panic!("unexpected family"),
        }
        assert_eq!(resolve_family(&font_system, ""), Family::SansSerif);
    }

    #[test]
    fn masks_align_body_and_outline_origins() {
        let mut raster = SwashImage::new();
        raster.placement.left = 2;
        raster.placement.top = -8;
        raster.placement.width = 1;
        raster.placement.height = 1;
        raster.data = vec![255];
        let masks = glyph_masks(&raster, 1).unwrap();
        assert_eq!((masks.body_offset_x, masks.body_offset_y), (2, 8));
        assert_eq!((masks.outline_offset_x, masks.outline_offset_y), (1, 7));
        assert_eq!((masks.outline_width, masks.outline_height), (3, 3));
    }
}

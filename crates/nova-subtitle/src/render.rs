//! Text layout and rasterization with cosmic-text + swash.
//!
//! No libass, mpv, FFmpeg or C text stack is involved: shaping, font matching
//! and glyph rasterization all run in pure Rust.

use cosmic_text::SwashImage;
use cosmic_text::{
    Attrs, Buffer, Color, Family, FontSystem, Metrics, Shaping, Style as FontStyle, SwashCache,
    SwashContent, UnderlineStyle, Weight, Wrap,
};

use crate::bitmap::Bitmap;
use crate::model::{Event, HorizontalAlignment, Rgba, SubtitleFormat, Track, VerticalAlignment};
use crate::tags::{parse_ass_text, StyledText};

/// Canvas options for one render call.
#[derive(Clone, Copy, Debug, Default)]
pub struct RenderOptions {
    /// Fill colour before drawing. `None` keeps a transparent canvas.
    pub background: Option<Rgba>,
}

/// Owns the system font database and the glyph cache. Create once, reuse.
pub struct Renderer {
    font_system: FontSystem,
    cache: SwashCache,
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
        }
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

    fn draw_event(&mut self, bitmap: &mut Bitmap, track: &Track, event: &Event) {
        let style = track.style_for(event);
        let parsed = match track.format() {
            SubtitleFormat::Srt => StyledText::plain(&event.text),
            SubtitleFormat::Ass => parse_ass_text(&event.text, style, track.styles()),
        };
        if parsed.spans.iter().all(|span| span.text.is_empty()) {
            return;
        }

        let canvas_width = bitmap.width as f32;
        let canvas_height = bitmap.height as f32;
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
        } else if self.font_available(&style.font_name) {
            Family::Name(style.font_name.trim())
        } else {
            Family::SansSerif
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
        let mut buffer = Buffer::new(&mut self.font_system, metrics);
        buffer.set_size(Some(max_width), None);
        buffer.set_wrap(Wrap::Word);
        buffer.set_rich_text(spans, &base_attrs, Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut self.font_system, false);

        let mut max_line_width = 0.0f32;
        let mut block_height = 0.0f32;
        for run in buffer.layout_runs() {
            max_line_width = max_line_width.max(run.line_w);
            block_height = block_height.max(run.line_top + run.line_height);
        }
        if max_line_width <= 0.0 && block_height <= 0.0 {
            return;
        }

        let alignment = parsed.alignment.unwrap_or(style.alignment);
        let horizontal = alignment.horizontal();
        let vertical = alignment.vertical();

        let (block_x, block_y, block_width) = if let Some((x, y)) = parsed.position {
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
            let block_width = max_width;
            let block_x = margin_l;
            let block_y = match vertical {
                VerticalAlignment::Top => margin_v,
                VerticalAlignment::Middle => (canvas_height - block_height) / 2.0,
                VerticalAlignment::Bottom => canvas_height - margin_v - block_height,
            };
            (block_x, block_y, block_width)
        };

        let outline = (style.outline * size_scale).round().clamp(0.0, 8.0) as i32;
        let shadow = (style.shadow * size_scale).round().clamp(0.0, 16.0) as i32;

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
                let Some(image) = self
                    .cache
                    .get_image(&mut self.font_system, physical.cache_key)
                else {
                    continue;
                };
                let x = line_x.round() as i32 + physical.x + image.placement.left;
                let y = block_y.round() as i32 + physical.y - image.placement.top;
                draw_glyph(
                    bitmap,
                    image,
                    x,
                    y,
                    colour,
                    outline,
                    shadow,
                    style.outline_colour,
                    style.back_colour,
                );
            }
        }
    }

    fn font_available(&self, name: &str) -> bool {
        self.font_system.db().faces().any(|face| {
            face.families
                .iter()
                .any(|(family, _)| family.eq_ignore_ascii_case(name.trim()))
        })
    }
}

fn to_cosmic(colour: Rgba) -> Color {
    Color::rgba(colour.r, colour.g, colour.b, colour.a)
}

fn from_cosmic(colour: Color) -> Rgba {
    let [r, g, b, a] = colour.as_rgba();
    Rgba::with_alpha(r, g, b, a)
}

#[allow(clippy::too_many_arguments)]
fn draw_glyph(
    bitmap: &mut Bitmap,
    image: &SwashImage,
    x: i32,
    y: i32,
    colour: Rgba,
    outline: i32,
    shadow: i32,
    outline_colour: Rgba,
    back_colour: Rgba,
) {
    if shadow > 0 && back_colour.a > 0 {
        blit(bitmap, image, x + shadow, y + shadow, back_colour);
    }
    if outline > 0 && outline_colour.a > 0 {
        let radius_squared = outline * outline;
        for dy in -outline..=outline {
            for dx in -outline..=outline {
                if dx == 0 && dy == 0 {
                    continue;
                }
                if dx * dx + dy * dy <= radius_squared {
                    blit(bitmap, image, x + dx, y + dy, outline_colour);
                }
            }
        }
    }
    blit(bitmap, image, x, y, colour);
}

fn blit(bitmap: &mut Bitmap, image: &SwashImage, x: i32, y: i32, colour: Rgba) {
    let width = image.placement.width as i32;
    let height = image.placement.height as i32;
    match image.content {
        SwashContent::Mask => {
            let mut index = 0;
            for row in 0..height {
                for column in 0..width {
                    let coverage = image.data[index] as u16;
                    index += 1;
                    if coverage == 0 {
                        continue;
                    }
                    bitmap.blend(
                        x + column,
                        y + row,
                        Rgba {
                            a: (coverage * colour.a as u16 / 255) as u8,
                            ..colour
                        },
                    );
                }
            }
        }
        SwashContent::Color => {
            let mut index = 0;
            for row in 0..height {
                for column in 0..width {
                    let alpha = image.data[index + 3] as u16;
                    if alpha > 0 {
                        bitmap.blend(
                            x + column,
                            y + row,
                            Rgba {
                                r: image.data[index],
                                g: image.data[index + 1],
                                b: image.data[index + 2],
                                a: (alpha * colour.a as u16 / 255) as u8,
                            },
                        );
                    }
                    index += 4;
                }
            }
        }
        SwashContent::SubpixelMask => {}
    }
}

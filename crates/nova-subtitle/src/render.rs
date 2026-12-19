//! Text layout and rasterization with cosmic-text + swash.
//!
//! No libass, mpv, FFmpeg or C text stack is involved: shaping, font matching,
//! true stroked outlines, soft blurred drop shadows, ASS vector drawings,
//! clipping, karaoke sweeps, fades, transforms, and HDR white-level luminance
//! scaling all run in pure Rust.

use cosmic_text::{
    render_decoration, Attrs, Buffer, Color, Family, FontSystem, Metrics, PhysicalGlyph,
    Renderer as DecorationRenderer, Shaping, Style as FontStyle, SwashCache, SwashContent,
    SwashImage, UnderlineStyle, Weight, Wrap,
};

use crate::atlas::{
    AtlasCommand, AtlasDecoration, AtlasFrame, AtlasGlyph, AtlasKey, GlyphAtlas, GlyphRect,
    InsertError,
};
use crate::bitmap::Bitmap;
use crate::model::{
    scale_rgba_for_hdr, Event, HorizontalAlignment, Rgba, Style, SubtitleFormat,
    SubtitleRenderOptions, Track, VerticalAlignment,
};
use crate::tags::{
    parse_ass_text, ClipRect, EvaluatedSpanStyle, KaraokeMode, KaraokeTiming, StyledText,
    VectorDrawing,
};

/// Canvas options for one render call (legacy/simple form).
#[derive(Clone, Copy, Debug, Default)]
pub struct RenderOptions {
    /// Fill colour before drawing. `None` keeps a transparent canvas.
    pub background: Option<Rgba>,
}

impl From<RenderOptions> for SubtitleRenderOptions {
    fn from(value: RenderOptions) -> Self {
        Self {
            background: value.background,
            ..Self::default()
        }
    }
}

/// Tightly cropped RGBA8 overlay produced for one cue or composite layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedOverlay {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Owns the system font database, glyph cache and GPU glyph atlas. Create once, reuse.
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

    /// Create a renderer with an explicit initial GPU glyph atlas edge size (`64..=MAX_ATLAS_SIZE`).
    pub fn with_atlas_size(atlas_size: u32) -> Self {
        Self {
            font_system: FontSystem::new(),
            cache: SwashCache::new(),
            atlas: GlyphAtlas::new(atlas_size),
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

    /// GPU draw commands for every cue active at `seconds`, with glyph masks baked
    /// into [`Self::atlas`]. No full-canvas RGBA buffer is allocated.
    pub fn atlas_track_at(
        &mut self,
        track: &Track,
        seconds: f64,
        width: u32,
        height: u32,
    ) -> Option<AtlasFrame> {
        self.atlas_track_at_with_options(
            track,
            seconds,
            width,
            height,
            &SubtitleRenderOptions::default(),
        )
    }

    /// GPU draw commands for every active cue at `seconds` with [`SubtitleRenderOptions`].
    pub fn atlas_track_at_with_options(
        &mut self,
        track: &Track,
        seconds: f64,
        width: u32,
        height: u32,
        options: &SubtitleRenderOptions,
    ) -> Option<AtlasFrame> {
        validate_canvas_dimensions(width, height)?;
        let track_time = options.track_time(seconds);
        let active: Vec<&Event> = track.active_at(track_time);
        self.build_atlas_events(track, &active, track_time, width, height, options)
    }

    /// GPU draw commands for one cue (evaluated at the cue's midpoint).
    pub fn atlas_frame(
        &mut self,
        track: &Track,
        event: &Event,
        width: u32,
        height: u32,
    ) -> Option<AtlasFrame> {
        let eval_time = if event.end > event.start {
            (event.start + event.end) * 0.5
        } else {
            event.start
        };
        self.atlas_frame_at(
            track,
            event,
            eval_time,
            width,
            height,
            &SubtitleRenderOptions::default(),
        )
    }

    /// GPU draw commands for one cue at an explicit `seconds` timestamp.
    pub fn atlas_frame_at(
        &mut self,
        track: &Track,
        event: &Event,
        seconds: f64,
        width: u32,
        height: u32,
        options: &SubtitleRenderOptions,
    ) -> Option<AtlasFrame> {
        validate_canvas_dimensions(width, height)?;
        self.build_atlas_events(track, &[event], seconds, width, height, options)
    }

    fn build_atlas_events(
        &mut self,
        track: &Track,
        events: &[&Event],
        seconds: f64,
        width: u32,
        height: u32,
        options: &SubtitleRenderOptions,
    ) -> Option<AtlasFrame> {
        if width == 0 || height == 0 || events.is_empty() {
            return Some(AtlasFrame::default());
        }
        let mut cleared_this_frame = false;
        loop {
            let mut frame = AtlasFrame::default();
            let mut attempt_result = Ok(());
            for &event in events {
                if let Err(err) = self
                    .append_atlas_event(track, event, seconds, width, height, options, &mut frame)
                {
                    attempt_result = Err(err);
                    break;
                }
            }
            match attempt_result {
                Ok(()) => return Some(frame),
                Err(InsertError::UnsupportedContent) => return Some(frame),
                Err(InsertError::GlyphTooLarge) => return None,
                Err(InsertError::AtlasFull) => {
                    if !cleared_this_frame && !self.atlas.is_empty() {
                        self.atlas.clear();
                        cleared_this_frame = true;
                        continue;
                    }
                    cleared_this_frame = true;
                    if !self.atlas.grow() {
                        return None;
                    }
                }
            }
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
        let full = SubtitleRenderOptions::from(*options);
        self.render_track_at_with_options(track, seconds, width, height, &full)
    }

    /// Render every cue active at `seconds` using full HDR/scale/delay [`SubtitleRenderOptions`].
    pub fn render_track_at_with_options(
        &mut self,
        track: &Track,
        seconds: f64,
        width: u32,
        height: u32,
        options: &SubtitleRenderOptions,
    ) -> Option<Bitmap> {
        let mut bitmap = Bitmap::new(
            width,
            height,
            options.background.unwrap_or(Rgba::TRANSPARENT),
        )?;
        let track_time = options.track_time(seconds);
        for event in track.active_at(track_time) {
            self.draw_event_at(&mut bitmap, track, event, track_time, options, false);
        }
        Some(bitmap)
    }

    /// Render one cue into a new bitmap (evaluated at the cue's midpoint if it has
    /// time-varying tags, or statically otherwise).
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
        let full = SubtitleRenderOptions::from(*options);
        let eval_time = if event.end > event.start {
            (event.start + event.end) * 0.5
        } else {
            event.start
        };
        self.render_event_at(track, event, eval_time, width, height, &full)
    }

    /// Render one cue at an explicit `seconds` timestamp using [`SubtitleRenderOptions`].
    pub fn render_event_at(
        &mut self,
        track: &Track,
        event: &Event,
        seconds: f64,
        width: u32,
        height: u32,
        options: &SubtitleRenderOptions,
    ) -> Option<Bitmap> {
        let mut bitmap = Bitmap::new(
            width,
            height,
            options.background.unwrap_or(Rgba::TRANSPARENT),
        )?;
        self.draw_event_at(&mut bitmap, track, event, seconds, options, false);
        Some(bitmap)
    }

    /// Render one cue into a tightly cropped RGBA8 overlay for GPU atlas packing.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render_event_overlay(
        &mut self,
        track: &Track,
        event: &Event,
        seconds: f64,
        width: u32,
        height: u32,
        options: &SubtitleRenderOptions,
        force_top: bool,
    ) -> Option<RenderedOverlay> {
        let mut temp_opts = *options;
        temp_opts.background = None;
        let mut canvas = Bitmap::new(width, height, Rgba::TRANSPARENT)?;
        self.draw_event_at(&mut canvas, track, event, seconds, &temp_opts, force_top);
        let (bx, by, bw, bh) = canvas.content_bounds()?;
        let cropped = canvas.crop(bx, by, bw, bh)?;
        Some(RenderedOverlay {
            x: bx as i32,
            y: by as i32,
            width: cropped.width,
            height: cropped.height,
            rgba: cropped.pixels,
        })
    }

    pub(crate) fn draw_event_at(
        &mut self,
        bitmap: &mut Bitmap,
        track: &Track,
        event: &Event,
        seconds: f64,
        options: &SubtitleRenderOptions,
        force_top: bool,
    ) {
        if bitmap.width == 0 || bitmap.height == 0 {
            return;
        }
        let style = track.style_for(event);
        let parsed = match track.format() {
            SubtitleFormat::Srt => StyledText::plain(&event.text),
            SubtitleFormat::Ass | SubtitleFormat::WebVtt => {
                parse_ass_text(&event.text, style, track.styles())
            }
        };
        if parsed
            .spans
            .iter()
            .all(|span| span.text.is_empty() && span.drawing.is_none())
        {
            return;
        }

        let t_ms = ((seconds - event.start).max(0.0)) * 1000.0;
        let duration_ms = ((event.end - event.start).max(0.0)) * 1000.0;
        let fade_opacity = parsed.fade_opacity(t_ms, duration_ms);
        if fade_opacity <= 0.001 {
            return;
        }

        let canvas_width = bitmap.width as f32;
        let canvas_height = bitmap.height as f32;
        let (play_res_x, play_res_y) = track.play_res();
        let scale_x = canvas_width / play_res_x.max(1.0);
        let scale_y = canvas_height / play_res_y.max(1.0);
        let user_scale = options.effective_scale();
        let size_scale = scale_y * user_scale;

        let clip = parsed.effective_clip(t_ms, duration_ms);
        let effective_pos = parsed.effective_position(t_ms, duration_ms);
        let mut alignment = parsed.alignment.unwrap_or(style.alignment);
        if force_top && effective_pos.is_none() {
            alignment = alignment.with_top_vertical();
        }

        let evaluated_spans: Vec<EvaluatedSpanStyle> = parsed
            .spans
            .iter()
            .map(|span| span.evaluate_style(style, t_ms, duration_ms))
            .collect();

        // Render vector drawing spans (`\p1`..`\pN`) first if present.
        for (span, eval) in parsed.spans.iter().zip(evaluated_spans.iter()) {
            if let Some(drawing) = &span.drawing {
                draw_vector_span(
                    bitmap,
                    drawing,
                    eval,
                    effective_pos,
                    alignment,
                    event,
                    style,
                    scale_x,
                    scale_y,
                    size_scale,
                    fade_opacity,
                    clip,
                    options,
                );
            }
        }

        // Collect text spans (excluding pure drawing spans).
        let text_indices: Vec<usize> = parsed
            .spans
            .iter()
            .enumerate()
            .filter_map(|(i, span)| (!span.text.is_empty()).then_some(i))
            .collect();
        if text_indices.is_empty() {
            return;
        }

        let base_size = (style.font_size * size_scale).max(1.0);
        let margin_l = event.margin_l.unwrap_or(style.margin_l) * scale_x;
        let margin_r = event.margin_r.unwrap_or(style.margin_r) * scale_x;
        let margin_v = event.margin_v.unwrap_or(style.margin_v) * scale_y;

        let resolved_families: Vec<Option<String>> = evaluated_spans
            .iter()
            .map(|eval| {
                if track.format() == SubtitleFormat::Srt || eval.font_name.trim().is_empty() {
                    None
                } else {
                    resolve_family_name(&self.font_system, &eval.font_name)
                }
            })
            .collect();

        let base_family_name =
            if track.format() == SubtitleFormat::Srt || style.font_name.trim().is_empty() {
                None
            } else {
                resolve_family_name(&self.font_system, &style.font_name)
            };
        let base_family = base_family_name
            .as_deref()
            .map(Family::Name)
            .unwrap_or(Family::SansSerif);
        let base_attrs = Attrs::new().family(base_family);

        let rich_spans: Vec<(&str, Attrs)> = text_indices
            .iter()
            .map(|&span_idx| {
                let span = &parsed.spans[span_idx];
                let eval = &evaluated_spans[span_idx];
                let family = resolved_families[span_idx]
                    .as_deref()
                    .map(Family::Name)
                    .unwrap_or(Family::SansSerif);
                let font_size = (eval.font_size * size_scale).max(1.0);
                let scaled_colour =
                    scale_rgba_for_hdr(eval.primary_colour.scale_alpha(fade_opacity), options);

                let mut attrs = Attrs::new()
                    .family(family)
                    .color(to_cosmic(scaled_colour))
                    .weight(Weight(eval.font_weight))
                    .style(if eval.italic {
                        FontStyle::Italic
                    } else {
                        FontStyle::Normal
                    })
                    .metrics(Metrics::new(font_size, font_size * 1.2))
                    .metadata(span_idx);
                if eval.underline {
                    attrs = attrs.underline(UnderlineStyle::Single);
                }
                if eval.strikeout {
                    attrs = attrs.strikethrough();
                }
                (span.text.as_str(), attrs)
            })
            .collect();

        let max_width = (canvas_width - margin_l - margin_r).max(1.0);
        let metrics = Metrics::new(base_size, base_size * 1.2);
        let mut buffer = Buffer::new(&mut self.font_system, metrics);
        buffer.set_size(Some(max_width), None);
        buffer.set_wrap(if effective_pos.is_some() {
            Wrap::Word
        } else {
            Wrap::WordOrGlyph
        });
        buffer.set_rich_text(rich_spans, &base_attrs, Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut self.font_system, false);

        let mut max_line_width = 0.0f32;
        for run in buffer.layout_runs() {
            max_line_width = max_line_width.max(run.line_w);
        }
        let block_height = buffer
            .layout_runs()
            .last()
            .map(|run| run.line_top + run.line_height)
            .unwrap_or(0.0);
        if max_line_width <= 0.0 && block_height <= 0.0 {
            return;
        }

        let horizontal = alignment.horizontal();
        let vertical = alignment.vertical();

        let (raw_block_x, raw_block_y, block_width) = if let Some((x, y)) = effective_pos {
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
        // ASS allows offscreen `\pos`/`\move`; ordinary cues stay clamped inside the canvas.
        let (block_x, block_y) = if effective_pos.is_some() {
            (raw_block_x, raw_block_y)
        } else {
            (
                raw_block_x.clamp(0.0, (canvas_width - max_line_width).max(0.0)),
                raw_block_y.clamp(0.0, (canvas_height - block_height).max(0.0)),
            )
        };

        // Compute per-span horizontal bounds for `\kf` karaoke sweeps.
        let mut span_x_bounds: Vec<Option<(f32, f32)>> = vec![None; parsed.spans.len()];
        for run in buffer.layout_runs() {
            let line_x = block_x
                + match horizontal {
                    HorizontalAlignment::Left => 0.0,
                    HorizontalAlignment::Center => (block_width - run.line_w) / 2.0,
                    HorizontalAlignment::Right => block_width - run.line_w,
                };
            for glyph in run.glyphs {
                let idx = glyph.metadata;
                if idx < span_x_bounds.len() {
                    let gx0 = line_x + glyph.x;
                    let gx1 = gx0 + glyph.w;
                    span_x_bounds[idx] = Some(match span_x_bounds[idx] {
                        Some((lo, hi)) => (lo.min(gx0), hi.max(gx1)),
                        None => (gx0, gx1),
                    });
                }
            }
        }

        // Bake glyph masks + decorations for 3-pass compositing (shadow -> outline -> fill).
        struct BakedGlyph {
            x: i32,
            y: i32,
            body_mask: Option<CoverageMask>,
            color_image: Option<ColorGlyph>,
            outline_mask: Option<CoverageMask>,
            shadow_mask: Option<CoverageMask>,
            outline_dx: i32,
            outline_dy: i32,
            shadow_dx: i32,
            shadow_dy: i32,
            primary_colour: Rgba,
            secondary_colour: Rgba,
            outline_colour: Rgba,
            shadow_colour: Rgba,
            sweep_split_x: Option<f32>,
        }

        struct BakedDecoration {
            x: i32,
            y: i32,
            width: u32,
            height: u32,
            border_x: f32,
            border_y: f32,
            shadow_dx: i32,
            shadow_dy: i32,
            colour: Rgba,
            outline_colour: Rgba,
            shadow_colour: Rgba,
        }

        let mut baked_glyphs: Vec<BakedGlyph> = Vec::new();
        let mut baked_decorations: Vec<BakedDecoration> = Vec::new();

        let default_cosmic_colour = to_cosmic(scale_rgba_for_hdr(
            style.primary_colour.scale_alpha(fade_opacity),
            options,
        ));

        for run in buffer.layout_runs() {
            let line_x = block_x
                + match horizontal {
                    HorizontalAlignment::Left => 0.0,
                    HorizontalAlignment::Center => (block_width - run.line_w) / 2.0,
                    HorizontalAlignment::Right => block_width - run.line_w,
                };

            // Emit underline / strikeout decorations from cosmic-text font metrics.
            let mut dec_style = None;
            for glyph in run.glyphs {
                let s_idx = glyph.metadata.min(parsed.spans.len().saturating_sub(1));
                let ev = &evaluated_spans[s_idx];
                if ev.underline || ev.strikeout {
                    dec_style = Some(ev);
                    break;
                }
            }
            if let Some(ev) = dec_style {
                let dec_border_x = (ev.border_x * size_scale).clamp(0.0, 16.0);
                let dec_border_y = (ev.border_y * size_scale).clamp(0.0, 16.0);
                let dec_shadow_dx = (ev.shadow_x * size_scale).round().clamp(-32.0, 32.0) as i32;
                let dec_shadow_dy = (ev.shadow_y * size_scale).round().clamp(-32.0, 32.0) as i32;
                let dec_outline_col =
                    scale_rgba_for_hdr(ev.outline_colour.scale_alpha(fade_opacity), options);
                let dec_shadow_col =
                    scale_rgba_for_hdr(ev.shadow_colour.scale_alpha(fade_opacity), options);
                let mut collector = RunDecorationCollector {
                    origin_x: line_x.round() as i32,
                    origin_y: block_y.round() as i32,
                    rects: Vec::new(),
                };
                render_decoration(&mut collector, &run, default_cosmic_colour);
                for (dx, dy, dw, dh, dcol) in collector.rects {
                    baked_decorations.push(BakedDecoration {
                        x: dx,
                        y: dy,
                        width: dw,
                        height: dh,
                        border_x: dec_border_x,
                        border_y: dec_border_y,
                        shadow_dx: dec_shadow_dx,
                        shadow_dy: dec_shadow_dy,
                        colour: dcol,
                        outline_colour: dec_outline_col,
                        shadow_colour: dec_shadow_col,
                    });
                }
            }

            for glyph in run.glyphs {
                let span_idx = glyph.metadata.min(parsed.spans.len().saturating_sub(1));
                let span = &parsed.spans[span_idx];
                let eval = &evaluated_spans[span_idx];
                let physical = glyph.physical((0.0, run.line_y), 1.0);

                // Resolve karaoke primary/secondary & outline visibility.
                let (fill_primary, fill_secondary, sweep_split_x, outline_active) =
                    resolve_karaoke(span.karaoke, eval, t_ms, span_x_bounds[span_idx]);

                let primary_colour =
                    scale_rgba_for_hdr(fill_primary.scale_alpha(fade_opacity), options);
                let secondary_colour =
                    scale_rgba_for_hdr(fill_secondary.scale_alpha(fade_opacity), options);
                let outline_colour = if outline_active {
                    scale_rgba_for_hdr(eval.outline_colour.scale_alpha(fade_opacity), options)
                } else {
                    Rgba::TRANSPARENT
                };
                let shadow_colour =
                    scale_rgba_for_hdr(eval.shadow_colour.scale_alpha(fade_opacity), options);

                let border_x = (eval.border_x * size_scale).clamp(0.0, 16.0);
                let border_y = (eval.border_y * size_scale).clamp(0.0, 16.0);
                let shadow_dx = (eval.shadow_x * size_scale).round().clamp(-32.0, 32.0) as i32;
                let shadow_dy = (eval.shadow_y * size_scale).round().clamp(-32.0, 32.0) as i32;
                let blur_sigma = ((eval.blur + eval.edge_blur * 0.5) * size_scale).clamp(0.0, 12.0);

                let Some(image) = self
                    .cache
                    .get_image(&mut self.font_system, physical.cache_key)
                else {
                    continue;
                };
                if image.placement.width == 0 || image.placement.height == 0 {
                    continue;
                }

                let gx = line_x.round() as i32 + physical.x + image.placement.left;
                let gy = block_y.round() as i32 + physical.y - image.placement.top;

                let (body_mask, color_image) = extract_glyph_surface(image);
                let has_border = border_x > 0.05 || border_y > 0.05;
                let has_outline = has_border && outline_colour.a > 0;
                let has_shadow = (shadow_dx != 0 || shadow_dy != 0) && shadow_colour.a > 0;

                let mut silhouette_mask = None;
                let mut outline_dx = 0i32;
                let mut outline_dy = 0i32;

                if let Some(ref body) = body_mask {
                    if has_outline || (has_border && has_shadow) {
                        let (mut dilated, pad_x, pad_y) =
                            dilate_elliptical_mask(body, border_x, border_y);
                        if blur_sigma > 0.05 {
                            let (blurred, bx, by) = gaussian_blur_mask(&dilated, blur_sigma);
                            dilated = blurred;
                            outline_dx = -(pad_x as i32) - bx as i32;
                            outline_dy = -(pad_y as i32) - by as i32;
                        } else {
                            outline_dx = -(pad_x as i32);
                            outline_dy = -(pad_y as i32);
                        }
                        silhouette_mask = Some(dilated);
                    }
                }

                let mut shadow_mask = None;
                let mut eff_shadow_dx = shadow_dx;
                let mut eff_shadow_dy = shadow_dy;

                if has_shadow {
                    let source = silhouette_mask.as_ref().or(body_mask.as_ref());
                    if let Some(src) = source {
                        let shadow_sigma = blur_sigma.max(0.75);
                        let (blurred, bx, by) = gaussian_blur_mask(src, shadow_sigma);
                        if silhouette_mask.is_some() {
                            eff_shadow_dx = shadow_dx + outline_dx - bx as i32;
                            eff_shadow_dy = shadow_dy + outline_dy - by as i32;
                        } else {
                            eff_shadow_dx = shadow_dx - bx as i32;
                            eff_shadow_dy = shadow_dy - by as i32;
                        }
                        shadow_mask = Some(blurred);
                    }
                }

                // Subtract body coverage from the outline mask to form an exterior ring,
                // preventing outline colour from bleeding inside translucent glyph fills.
                let outline_mask = if has_outline {
                    silhouette_mask.map(|mut ring| {
                        if let Some(ref body) = body_mask {
                            subtract_interior_mask(
                                &mut ring,
                                body,
                                (-outline_dx).max(0) as usize,
                                (-outline_dy).max(0) as usize,
                            );
                        }
                        ring
                    })
                } else {
                    None
                };

                // If `\blur` is set without an outline, softly blur the fill mask too.
                let body_mask = if !has_outline && blur_sigma > 0.05 {
                    body_mask.map(|m| {
                        let (blurred, _, _) = gaussian_blur_mask(&m, blur_sigma * 0.6);
                        blurred
                    })
                } else {
                    body_mask
                };

                baked_glyphs.push(BakedGlyph {
                    x: gx,
                    y: gy,
                    body_mask,
                    color_image,
                    outline_mask,
                    shadow_mask,
                    outline_dx,
                    outline_dy,
                    shadow_dx: eff_shadow_dx,
                    shadow_dy: eff_shadow_dy,
                    primary_colour,
                    secondary_colour,
                    outline_colour,
                    shadow_colour,
                    sweep_split_x,
                });
            }
        }

        // Pass 1: Soft drop shadows (behind all outlines & fills).
        for dec in &baked_decorations {
            if (dec.shadow_dx != 0 || dec.shadow_dy != 0) && dec.shadow_colour.a > 0 {
                let pad_x = dec.border_x.ceil() as i32;
                let pad_y = dec.border_y.ceil() as i32;
                fill_rect_clipped(
                    bitmap,
                    dec.x + dec.shadow_dx - pad_x,
                    dec.y + dec.shadow_dy - pad_y,
                    (dec.width as i32 + pad_x * 2).max(0) as u32,
                    (dec.height as i32 + pad_y * 2).max(0) as u32,
                    dec.shadow_colour,
                    clip,
                    scale_x,
                    scale_y,
                );
            }
        }
        for g in &baked_glyphs {
            if let Some(ref mask) = g.shadow_mask {
                blit_mask_clipped(
                    bitmap,
                    mask,
                    g.x + g.shadow_dx,
                    g.y + g.shadow_dy,
                    g.shadow_colour,
                    clip,
                    scale_x,
                    scale_y,
                );
            }
        }

        // Pass 2: True stroked outlines (behind all fills).
        for dec in &baked_decorations {
            if (dec.border_x > 0.05 || dec.border_y > 0.05) && dec.outline_colour.a > 0 {
                let pad_x = dec.border_x.ceil() as i32;
                let pad_y = dec.border_y.ceil() as i32;
                fill_rect_clipped(
                    bitmap,
                    dec.x - pad_x,
                    dec.y - pad_y,
                    (dec.width as i32 + pad_x * 2).max(0) as u32,
                    (dec.height as i32 + pad_y * 2).max(0) as u32,
                    dec.outline_colour,
                    clip,
                    scale_x,
                    scale_y,
                );
            }
        }
        for g in &baked_glyphs {
            if let Some(ref mask) = g.outline_mask {
                blit_mask_clipped(
                    bitmap,
                    mask,
                    g.x + g.outline_dx,
                    g.y + g.outline_dy,
                    g.outline_colour,
                    clip,
                    scale_x,
                    scale_y,
                );
            }
        }

        // Pass 3: Foreground glyph fills & decorations.
        for dec in &baked_decorations {
            fill_rect_clipped(
                bitmap, dec.x, dec.y, dec.width, dec.height, dec.colour, clip, scale_x, scale_y,
            );
        }
        for g in &baked_glyphs {
            if let Some(ref mask) = g.body_mask {
                if let Some(split_x) = g.sweep_split_x {
                    blit_mask_karaoke_clipped(
                        bitmap,
                        mask,
                        g.x,
                        g.y,
                        g.primary_colour,
                        g.secondary_colour,
                        split_x,
                        clip,
                        scale_x,
                        scale_y,
                    );
                } else {
                    blit_mask_clipped(
                        bitmap,
                        mask,
                        g.x,
                        g.y,
                        g.primary_colour,
                        clip,
                        scale_x,
                        scale_y,
                    );
                }
            } else if let Some(ref color_img) = g.color_image {
                blit_color_clipped(
                    bitmap,
                    color_img,
                    g.x,
                    g.y,
                    g.primary_colour.a,
                    options,
                    clip,
                    scale_x,
                    scale_y,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn append_atlas_event(
        &mut self,
        track: &Track,
        event: &Event,
        seconds: f64,
        width: u32,
        height: u32,
        options: &SubtitleRenderOptions,
        frame: &mut AtlasFrame,
    ) -> Result<(), InsertError> {
        if width == 0 || height == 0 {
            return Ok(());
        }
        let style = track.style_for(event);
        let parsed = match track.format() {
            SubtitleFormat::Srt => StyledText::plain(&event.text),
            SubtitleFormat::Ass | SubtitleFormat::WebVtt => {
                parse_ass_text(&event.text, style, track.styles())
            }
        };
        let text_indices: Vec<usize> = parsed
            .spans
            .iter()
            .enumerate()
            .filter_map(|(i, span)| (!span.text.is_empty()).then_some(i))
            .collect();
        if text_indices.is_empty() {
            return Ok(());
        }

        let t_ms = ((seconds - event.start).max(0.0)) * 1000.0;
        let duration_ms = ((event.end - event.start).max(0.0)) * 1000.0;
        let fade_opacity = parsed.fade_opacity(t_ms, duration_ms);
        if fade_opacity <= 0.001 {
            return Ok(());
        }

        let canvas_width = width as f32;
        let canvas_height = height as f32;
        let (play_res_x, play_res_y) = track.play_res();
        let scale_x = canvas_width / play_res_x.max(1.0);
        let scale_y = canvas_height / play_res_y.max(1.0);
        let size_scale = scale_y * options.effective_scale();

        let effective_pos = parsed.effective_position(t_ms, duration_ms);
        let alignment = parsed.alignment.unwrap_or(style.alignment);

        let evaluated_spans: Vec<EvaluatedSpanStyle> = parsed
            .spans
            .iter()
            .map(|span| span.evaluate_style(style, t_ms, duration_ms))
            .collect();

        let base_size = (style.font_size * size_scale).max(1.0);
        let margin_l = event.margin_l.unwrap_or(style.margin_l) * scale_x;
        let margin_r = event.margin_r.unwrap_or(style.margin_r) * scale_x;
        let margin_v = event.margin_v.unwrap_or(style.margin_v) * scale_y;

        let resolved_families: Vec<Option<String>> = evaluated_spans
            .iter()
            .map(|eval| {
                if track.format() == SubtitleFormat::Srt || eval.font_name.trim().is_empty() {
                    None
                } else {
                    resolve_family_name(&self.font_system, &eval.font_name)
                }
            })
            .collect();

        let base_family_name =
            if track.format() == SubtitleFormat::Srt || style.font_name.trim().is_empty() {
                None
            } else {
                resolve_family_name(&self.font_system, &style.font_name)
            };
        let base_family = base_family_name
            .as_deref()
            .map(Family::Name)
            .unwrap_or(Family::SansSerif);
        let base_attrs = Attrs::new().family(base_family);

        let rich_spans: Vec<(&str, Attrs)> = text_indices
            .iter()
            .map(|&span_idx| {
                let span = &parsed.spans[span_idx];
                let eval = &evaluated_spans[span_idx];
                let family = resolved_families[span_idx]
                    .as_deref()
                    .map(Family::Name)
                    .unwrap_or(Family::SansSerif);
                let font_size = (eval.font_size * size_scale).max(1.0);
                let scaled_colour =
                    scale_rgba_for_hdr(eval.primary_colour.scale_alpha(fade_opacity), options);

                let mut attrs = Attrs::new()
                    .family(family)
                    .color(to_cosmic(scaled_colour))
                    .weight(Weight(eval.font_weight))
                    .style(if eval.italic {
                        FontStyle::Italic
                    } else {
                        FontStyle::Normal
                    })
                    .metrics(Metrics::new(font_size, font_size * 1.2))
                    .metadata(span_idx);
                if eval.underline {
                    attrs = attrs.underline(UnderlineStyle::Single);
                }
                if eval.strikeout {
                    attrs = attrs.strikethrough();
                }
                (span.text.as_str(), attrs)
            })
            .collect();

        let max_width = (canvas_width - margin_l - margin_r).max(1.0);
        let metrics = Metrics::new(base_size, base_size * 1.2);
        let mut buffer = Buffer::new(&mut self.font_system, metrics);
        buffer.set_size(Some(max_width), None);
        buffer.set_wrap(if effective_pos.is_some() {
            Wrap::Word
        } else {
            Wrap::WordOrGlyph
        });
        buffer.set_rich_text(rich_spans, &base_attrs, Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut self.font_system, false);

        let mut max_line_width = 0.0f32;
        for run in buffer.layout_runs() {
            max_line_width = max_line_width.max(run.line_w);
        }
        let block_height = buffer
            .layout_runs()
            .last()
            .map(|run| run.line_top + run.line_height)
            .unwrap_or(0.0);
        if max_line_width <= 0.0 && block_height <= 0.0 {
            return Ok(());
        }

        let horizontal = alignment.horizontal();
        let vertical = alignment.vertical();
        let (raw_block_x, raw_block_y, block_width) = if let Some((x, y)) = effective_pos {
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
        let (block_x, block_y) = if effective_pos.is_some() {
            (raw_block_x, raw_block_y)
        } else {
            (
                raw_block_x.clamp(0.0, (canvas_width - max_line_width).max(0.0)),
                raw_block_y.clamp(0.0, (canvas_height - block_height).max(0.0)),
            )
        };

        let mut span_x_bounds: Vec<Option<(f32, f32)>> = vec![None; parsed.spans.len()];
        for run in buffer.layout_runs() {
            let line_x = block_x
                + match horizontal {
                    HorizontalAlignment::Left => 0.0,
                    HorizontalAlignment::Center => (block_width - run.line_w) / 2.0,
                    HorizontalAlignment::Right => block_width - run.line_w,
                };
            for glyph in run.glyphs {
                let idx = glyph.metadata;
                if idx < span_x_bounds.len() {
                    let gx0 = line_x + glyph.x;
                    let gx1 = gx0 + glyph.w;
                    span_x_bounds[idx] = Some(match span_x_bounds[idx] {
                        Some((lo, hi)) => (lo.min(gx0), hi.max(gx1)),
                        None => (gx0, gx1),
                    });
                }
            }
        }

        let default_cosmic_colour = to_cosmic(scale_rgba_for_hdr(
            style.primary_colour.scale_alpha(fade_opacity),
            options,
        ));

        for run in buffer.layout_runs() {
            let line_x = block_x
                + match horizontal {
                    HorizontalAlignment::Left => 0.0,
                    HorizontalAlignment::Center => (block_width - run.line_w) / 2.0,
                    HorizontalAlignment::Right => block_width - run.line_w,
                };

            for glyph in run.glyphs {
                let span_idx = glyph.metadata.min(parsed.spans.len().saturating_sub(1));
                let span = &parsed.spans[span_idx];
                let eval = &evaluated_spans[span_idx];
                let physical = glyph.physical((0.0, run.line_y), 1.0);

                let (fill_primary, _fill_secondary, _sweep_split_x, outline_active) =
                    resolve_karaoke(span.karaoke, eval, t_ms, span_x_bounds[span_idx]);

                let colour = scale_rgba_for_hdr(fill_primary.scale_alpha(fade_opacity), options);
                let outline_colour = if outline_active {
                    scale_rgba_for_hdr(eval.outline_colour.scale_alpha(fade_opacity), options)
                } else {
                    Rgba::TRANSPARENT
                };
                let shadow_colour =
                    scale_rgba_for_hdr(eval.shadow_colour.scale_alpha(fade_opacity), options);

                let outline = ((eval.border_x.max(eval.border_y)) * size_scale)
                    .round()
                    .clamp(0.0, 16.0) as u16;
                let shadow_dx = (eval.shadow_x * size_scale).round().clamp(-32.0, 32.0) as i32;
                let shadow_dy = (eval.shadow_y * size_scale).round().clamp(-32.0, 32.0) as i32;

                let Some(image) = self
                    .cache
                    .get_image(&mut self.font_system, physical.cache_key)
                else {
                    continue;
                };
                if image.placement.width == 0 || image.placement.height == 0 {
                    continue;
                }

                let key = AtlasKey::new(physical.cache_key, outline);
                let packed = match self.atlas.try_insert_no_evict(key, image, outline) {
                    Ok(p) => p,
                    Err(InsertError::UnsupportedContent) => continue,
                    Err(err @ (InsertError::AtlasFull | InsertError::GlyphTooLarge)) => {
                        return Err(err);
                    }
                };

                let origin_x = line_x.round() as i32 + physical.x;
                let origin_y = block_y.round() as i32 + physical.y;

                let clipped_body = packed
                    .body
                    .clip_to_canvas(origin_x, origin_y, width, height);
                let clipped_outline = packed
                    .outline
                    .and_then(|r| r.clip_to_canvas(origin_x, origin_y, width, height));
                let has_shadow = (shadow_dx != 0 || shadow_dy != 0) && shadow_colour.a > 0;
                let clipped_shadow = if has_shadow {
                    let shadow_src = packed.silhouette.unwrap_or(packed.body);
                    shadow_src.clip_to_canvas(
                        origin_x + shadow_dx,
                        origin_y + shadow_dy,
                        width,
                        height,
                    )
                } else {
                    None
                };

                if clipped_body.is_none() && clipped_outline.is_none() && clipped_shadow.is_none() {
                    continue;
                }

                let body_rect = clipped_body.unwrap_or(GlyphRect {
                    x: packed.body.x,
                    y: packed.body.y,
                    width: 0,
                    height: 0,
                    offset_x: 0,
                    offset_y: 0,
                });

                let cmd_glyph = AtlasGlyph {
                    body: body_rect,
                    outline: clipped_outline,
                    shadow: clipped_shadow,
                    x: origin_x,
                    y: origin_y,
                    shadow_dx,
                    shadow_dy,
                    colour,
                    outline_colour,
                    shadow_colour,
                };
                frame.glyphs.push(cmd_glyph);
                frame.commands.push(AtlasCommand::Glyph(cmd_glyph));
            }

            let mut collector = RunDecorationCollector {
                origin_x: line_x.round() as i32,
                origin_y: block_y.round() as i32,
                rects: Vec::new(),
            };
            render_decoration(&mut collector, &run, default_cosmic_colour);
            for (dx, dy, dw, dh, dcol) in collector.rects {
                let raw_dec = AtlasDecoration {
                    x: dx,
                    y: dy,
                    width: dw,
                    height: dh,
                    colour: dcol,
                };
                if let Some(clipped) = raw_dec.clip_to_canvas(width, height) {
                    frame.decorations.push(clipped);
                    frame.commands.push(AtlasCommand::Decoration(clipped));
                }
            }
        }
        Ok(())
    }
}

fn validate_canvas_dimensions(width: u32, height: u32) -> Option<()> {
    (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    Some(())
}

struct RunDecorationCollector {
    origin_x: i32,
    origin_y: i32,
    rects: Vec<(i32, i32, u32, u32, Rgba)>,
}

impl DecorationRenderer for RunDecorationCollector {
    fn rectangle(&mut self, x: i32, y: i32, width: u32, height: u32, colour: Color) {
        self.rects.push((
            self.origin_x + x,
            self.origin_y + y,
            width,
            height,
            from_cosmic(colour),
        ));
    }

    fn glyph(&mut self, _: PhysicalGlyph, _: Color) {}
}

/// Resolve the first installed font family from an ASS comma-separated font list,
/// using Unicode-aware case-insensitive matching and returning the matched face's
/// canonical family name on exact, PostScript, or prefix matches.
fn resolve_family_name(font_system: &FontSystem, requested: &str) -> Option<String> {
    let db = font_system.db();
    for token in requested
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        let lower = token.to_lowercase();
        if let Some(exact) = db.faces().find_map(|face| {
            face.families
                .iter()
                .find(|(family, _)| family.to_lowercase() == lower)
                .map(|(family, _)| family.clone())
        }) {
            return Some(exact);
        }
        if let Some(canonical) = db.faces().find_map(|face| {
            if face.post_script_name.to_lowercase() == lower {
                return face.families.first().map(|(family, _)| family.clone());
            }
            face.families
                .iter()
                .find(|(family, _)| family.to_lowercase().starts_with(&lower))
                .map(|(family, _)| family.clone())
        }) {
            return Some(canonical);
        }
    }
    None
}

/// Subtract interior glyph body coverage from a dilated silhouette mask so outline
/// colour does not bleed through translucent primary fills.
fn subtract_interior_mask(
    ring: &mut CoverageMask,
    body: &CoverageMask,
    offset_x: usize,
    offset_y: usize,
) {
    let rw = ring.width as usize;
    let rh = ring.height as usize;
    let bw = body.width as usize;
    let bh = body.height as usize;
    for by in 0..bh {
        let ry = by + offset_y;
        if ry >= rh {
            break;
        }
        for bx in 0..bw {
            let rx = bx + offset_x;
            if rx < rw {
                let idx = ry * rw + rx;
                ring.data[idx] = ring.data[idx].saturating_sub(body.data[by * bw + bx]);
            }
        }
    }
}

fn resolve_karaoke(
    karaoke: Option<KaraokeTiming>,
    eval: &EvaluatedSpanStyle,
    t_ms: f64,
    x_bounds: Option<(f32, f32)>,
) -> (Rgba, Rgba, Option<f32>, bool) {
    let Some(k) = karaoke else {
        return (eval.primary_colour, eval.secondary_colour, None, true);
    };
    let p = k.progress_at(t_ms);
    match k.mode {
        KaraokeMode::Fill => {
            if p >= 1.0 {
                (eval.primary_colour, eval.secondary_colour, None, true)
            } else {
                (eval.secondary_colour, eval.secondary_colour, None, true)
            }
        }
        KaraokeMode::Outline => (eval.primary_colour, eval.secondary_colour, None, p >= 1.0),
        KaraokeMode::Sweep => {
            if p <= 0.0 {
                (eval.secondary_colour, eval.secondary_colour, None, true)
            } else if p >= 1.0 {
                (eval.primary_colour, eval.secondary_colour, None, true)
            } else if let Some((x0, x1)) = x_bounds {
                let split_x = x0 + (x1 - x0) * p;
                (
                    eval.primary_colour,
                    eval.secondary_colour,
                    Some(split_x),
                    true,
                )
            } else {
                let blended = eval.secondary_colour.lerp(eval.primary_colour, p);
                (blended, eval.secondary_colour, None, true)
            }
        }
    }
}

/// 8-bit single-channel coverage mask.
#[derive(Clone, Debug)]
pub(crate) struct CoverageMask {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

struct ColorGlyph {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

fn extract_glyph_surface(image: &SwashImage) -> (Option<CoverageMask>, Option<ColorGlyph>) {
    let width = image.placement.width;
    let height = image.placement.height;
    match image.content {
        SwashContent::Mask => (
            Some(CoverageMask {
                width,
                height,
                data: image.data.clone(),
            }),
            None,
        ),
        SwashContent::Color => (
            None,
            Some(ColorGlyph {
                width,
                height,
                rgba: image.data.clone(),
            }),
        ),
        SwashContent::SubpixelMask => {
            // Average RGB subpixel coverages into a neutral grayscale mask.
            let mut data = Vec::with_capacity((width as usize) * (height as usize));
            for rgb in image.data.as_chunks::<3>().0 {
                let avg = ((rgb[0] as u16 + rgb[1] as u16 + rgb[2] as u16) / 3) as u8;
                data.push(avg);
            }
            (
                Some(CoverageMask {
                    width,
                    height,
                    data,
                }),
                None,
            )
        }
    }
}

/// Morphological / Euclidean distance-field elliptical dilation for true stroked outlines.
///
/// Produces a single unified coverage mask with smooth anti-aliased edges for fractional
/// radii `(rx, ry)`, eliminating the double-blending artifacts of repeated glyph stamping.
pub(crate) fn dilate_elliptical_mask(
    src: &CoverageMask,
    rx: f32,
    ry: f32,
) -> (CoverageMask, u32, u32) {
    let rx = rx.clamp(0.0, 16.0);
    let ry = ry.clamp(0.0, 16.0);
    let pad_x = rx.ceil() as u32;
    let pad_y = ry.ceil() as u32;
    let out_w = src.width + pad_x * 2;
    let out_h = src.height + pad_y * 2;
    let mut out = vec![0u8; (out_w as usize) * (out_h as usize)];

    if pad_x == 0 && pad_y == 0 {
        out.copy_from_slice(&src.data);
        return (
            CoverageMask {
                width: out_w,
                height: out_h,
                data: out,
            },
            0,
            0,
        );
    }

    // Build smooth distance-weighted elliptical kernel with a half-pixel AA feather.
    let inv_rx = if rx > 0.05 { 1.0 / rx } else { 0.0 };
    let inv_ry = if ry > 0.05 { 1.0 / ry } else { 0.0 };
    let aa_band = 0.5 / rx.max(ry).max(1.0);

    let mut kernel: Vec<(i32, i32, u16)> = Vec::new();
    let iy_max = pad_y as i32;
    let ix_max = pad_x as i32;
    for dy in -iy_max..=iy_max {
        for dx in -ix_max..=ix_max {
            let nx = if inv_rx > 0.0 {
                dx as f32 * inv_rx
            } else if dx == 0 {
                0.0
            } else {
                2.0
            };
            let ny = if inv_ry > 0.0 {
                dy as f32 * inv_ry
            } else if dy == 0 {
                0.0
            } else {
                2.0
            };
            let dist = (nx * nx + ny * ny).sqrt();
            let weight = if dist <= 1.0 {
                1.0
            } else if dist < 1.0 + aa_band {
                (1.0 + aa_band - dist) / aa_band
            } else {
                0.0
            };
            if weight > 0.0 {
                kernel.push((dx, dy, (weight * 255.0).round().clamp(1.0, 255.0) as u16));
            }
        }
    }

    let sw = src.width as usize;
    let sh = src.height as usize;
    let ow = out_w as usize;
    let px = pad_x as i32;
    let py = pad_y as i32;

    for sy in 0..sh {
        let row_base = sy * sw;
        for sx in 0..sw {
            let cov = src.data[row_base + sx] as u16;
            if cov == 0 {
                continue;
            }
            let cx = sx as i32 + px;
            let cy = sy as i32 + py;
            for &(dx, dy, kw) in &kernel {
                let ox = (cx + dx) as usize;
                let oy = (cy + dy) as usize;
                let val = ((cov * kw + 127) / 255) as u8;
                let slot = &mut out[oy * ow + ox];
                if val > *slot {
                    *slot = val;
                }
            }
        }
    }

    (
        CoverageMask {
            width: out_w,
            height: out_h,
            data: out,
        },
        pad_x,
        pad_y,
    )
}

/// Separable 2-pass Gaussian blur for soft drop shadows and `\blur` / `\be` edges.
pub(crate) fn gaussian_blur_mask(src: &CoverageMask, sigma: f32) -> (CoverageMask, u32, u32) {
    let sigma = sigma.clamp(0.1, 12.0);
    let radius = (sigma * 2.25).ceil().clamp(1.0, 14.0) as usize;
    let mut weights = Vec::with_capacity(radius * 2 + 1);
    let two_sigma_sq = 2.0 * sigma * sigma;
    let mut sum = 0.0f32;
    for i in -(radius as i32)..=(radius as i32) {
        let w = (-(i as f32 * i as f32) / two_sigma_sq).exp();
        weights.push(w);
        sum += w;
    }
    for w in &mut weights {
        *w /= sum;
    }

    let out_w = src.width as usize + radius * 2;
    let out_h = src.height as usize + radius * 2;
    let mut horiz = vec![0.0f32; out_w * out_h];
    let sw = src.width as usize;
    let sh = src.height as usize;

    // Horizontal pass (with zero-padded border of `radius`).
    for sy in 0..sh {
        let src_row = &src.data[sy * sw..(sy + 1) * sw];
        let dst_row = &mut horiz[(sy + radius) * out_w..(sy + radius + 1) * out_w];
        for (ox, slot) in dst_row.iter_mut().enumerate() {
            let mut acc = 0.0f32;
            for (k, &w) in weights.iter().enumerate() {
                let sx = ox as isize + k as isize - (2 * radius as isize);
                if sx >= 0 && (sx as usize) < sw {
                    acc += src_row[sx as usize] as f32 * w;
                }
            }
            *slot = acc;
        }
    }

    // Vertical pass.
    let mut out = vec![0u8; out_w * out_h];
    for oy in 0..out_h {
        for ox in 0..out_w {
            let mut acc = 0.0f32;
            for (k, &w) in weights.iter().enumerate() {
                let hy = oy as isize + k as isize - radius as isize;
                if hy >= 0 && (hy as usize) < out_h {
                    acc += horiz[(hy as usize) * out_w + ox] * w;
                }
            }
            out[oy * out_w + ox] = acc.round().clamp(0.0, 255.0) as u8;
        }
    }

    (
        CoverageMask {
            width: out_w as u32,
            height: out_h as u32,
            data: out,
        },
        radius as u32,
        radius as u32,
    )
}

#[allow(clippy::too_many_arguments)]
fn draw_vector_span(
    bitmap: &mut Bitmap,
    drawing: &VectorDrawing,
    eval: &EvaluatedSpanStyle,
    effective_pos: Option<(f32, f32)>,
    alignment: crate::model::Alignment,
    event: &Event,
    style: &Style,
    scale_x: f32,
    scale_y: f32,
    size_scale: f32,
    fade_opacity: f32,
    clip: Option<ClipRect>,
    options: &SubtitleRenderOptions,
) {
    let Some((min_x, min_y, max_x, max_y)) = drawing.bounds() else {
        return;
    };
    let polygons = drawing.flatten_polygons();
    if polygons.is_empty() {
        return;
    }

    let user_scale = options.effective_scale();
    let sx = scale_x * user_scale;
    let sy = scale_y * user_scale;
    let draw_w = ((max_x - min_x) * sx).ceil().max(1.0) as u32;
    let draw_h = ((max_y - min_y) * sy).ceil().max(1.0) as u32;
    if draw_w > 4096 || draw_h > 4096 {
        return;
    }

    let margin_l = event.margin_l.unwrap_or(style.margin_l) * scale_x;
    let margin_r = event.margin_r.unwrap_or(style.margin_r) * scale_x;
    let margin_v = event.margin_v.unwrap_or(style.margin_v) * scale_y;

    let (origin_x, origin_y) = if let Some((px, py)) = effective_pos {
        let ax = px * scale_x;
        let ay = py * scale_y;
        let ox = match alignment.horizontal() {
            HorizontalAlignment::Left => ax,
            HorizontalAlignment::Center => ax - draw_w as f32 / 2.0,
            HorizontalAlignment::Right => ax - draw_w as f32,
        };
        let oy = match alignment.vertical() {
            VerticalAlignment::Top => ay,
            VerticalAlignment::Middle => ay - draw_h as f32 / 2.0,
            VerticalAlignment::Bottom => ay - draw_h as f32,
        };
        (ox, oy + drawing.baseline_offset * sy)
    } else {
        let ox = match alignment.horizontal() {
            HorizontalAlignment::Left => margin_l,
            HorizontalAlignment::Center => (bitmap.width as f32 - draw_w as f32) / 2.0,
            HorizontalAlignment::Right => bitmap.width as f32 - margin_r - draw_w as f32,
        };
        let oy = match alignment.vertical() {
            VerticalAlignment::Top => margin_v,
            VerticalAlignment::Middle => (bitmap.height as f32 - draw_h as f32) / 2.0,
            VerticalAlignment::Bottom => bitmap.height as f32 - margin_v - draw_h as f32,
        };
        (ox, oy + drawing.baseline_offset * sy)
    };

    // Even-odd scanline rasterization into a coverage mask.
    let mut mask_data = vec![0u8; (draw_w as usize) * (draw_h as usize)];
    let mut intersections: Vec<f32> = Vec::new();
    for row in 0..draw_h {
        let sample_y = min_y + (row as f32 + 0.5) / sy;
        intersections.clear();
        for poly in &polygons {
            for i in 0..poly.len() {
                let (x0, y0) = poly[i];
                let (x1, y1) = poly[(i + 1) % poly.len()];
                if (y0 <= sample_y && y1 > sample_y) || (y1 <= sample_y && y0 > sample_y) {
                    let t = (sample_y - y0) / (y1 - y0);
                    let ix = (x0 + t * (x1 - x0) - min_x) * sx;
                    intersections.push(ix);
                }
            }
        }
        intersections.sort_by(|a, b| a.total_cmp(b));
        for pair in intersections.as_chunks::<2>().0 {
            let x_start = pair[0].floor().clamp(0.0, draw_w as f32) as u32;
            let x_end = pair[1].ceil().clamp(0.0, draw_w as f32) as u32;
            let row_off = (row as usize) * (draw_w as usize);
            for col in x_start..x_end {
                mask_data[row_off + col as usize] = 255;
            }
        }
    }

    let body = CoverageMask {
        width: draw_w,
        height: draw_h,
        data: mask_data,
    };

    let primary = scale_rgba_for_hdr(eval.primary_colour.scale_alpha(fade_opacity), options);
    let outline_col = scale_rgba_for_hdr(eval.outline_colour.scale_alpha(fade_opacity), options);
    let shadow_col = scale_rgba_for_hdr(eval.shadow_colour.scale_alpha(fade_opacity), options);
    let border_x = (eval.border_x * size_scale).clamp(0.0, 16.0);
    let border_y = (eval.border_y * size_scale).clamp(0.0, 16.0);
    let shadow_dx = (eval.shadow_x * size_scale).round().clamp(-32.0, 32.0) as i32;
    let shadow_dy = (eval.shadow_y * size_scale).round().clamp(-32.0, 32.0) as i32;
    let ox = origin_x.round() as i32;
    let oy = origin_y.round() as i32;

    let outline = if (border_x > 0.05 || border_y > 0.05) && outline_col.a > 0 {
        Some(dilate_elliptical_mask(&body, border_x, border_y))
    } else {
        None
    };

    if (shadow_dx != 0 || shadow_dy != 0) && shadow_col.a > 0 {
        let (src, pad_x, pad_y) = match &outline {
            Some((m, px, py)) => (m, *px as i32, *py as i32),
            None => (&body, 0, 0),
        };
        let (blurred, bx, by) = gaussian_blur_mask(src, (eval.blur * size_scale).max(0.75));
        blit_mask_clipped(
            bitmap,
            &blurred,
            ox + shadow_dx - pad_x - bx as i32,
            oy + shadow_dy - pad_y - by as i32,
            shadow_col,
            clip,
            scale_x,
            scale_y,
        );
    }

    if let Some((mut out_mask, px, py)) = outline {
        subtract_interior_mask(&mut out_mask, &body, px as usize, py as usize);
        blit_mask_clipped(
            bitmap,
            &out_mask,
            ox - px as i32,
            oy - py as i32,
            outline_col,
            clip,
            scale_x,
            scale_y,
        );
    }

    blit_mask_clipped(bitmap, &body, ox, oy, primary, clip, scale_x, scale_y);
}

fn to_cosmic(colour: Rgba) -> Color {
    Color::rgba(colour.r, colour.g, colour.b, colour.a)
}

fn from_cosmic(colour: Color) -> Rgba {
    let [r, g, b, a] = colour.as_rgba();
    Rgba::with_alpha(r, g, b, a)
}

#[allow(clippy::too_many_arguments)]
fn blit_mask_clipped(
    bitmap: &mut Bitmap,
    mask: &CoverageMask,
    x: i32,
    y: i32,
    colour: Rgba,
    clip: Option<ClipRect>,
    scale_x: f32,
    scale_y: f32,
) {
    if colour.a == 0 {
        return;
    }
    let width = mask.width as i32;
    let height = mask.height as i32;
    let mut index = 0usize;
    for row in 0..height {
        let py = y + row;
        if py < 0 || py >= bitmap.height as i32 {
            index += width as usize;
            continue;
        }
        for col in 0..width {
            let coverage = mask.data[index] as u16;
            index += 1;
            if coverage == 0 {
                continue;
            }
            let px = x + col;
            if px < 0 || px >= bitmap.width as i32 {
                continue;
            }
            if let Some(c) = clip {
                if !c.allows_pixel(px, py, scale_x, scale_y) {
                    continue;
                }
            }
            bitmap.blend(
                px,
                py,
                Rgba {
                    a: ((coverage * colour.a as u16 + 127) / 255) as u8,
                    ..colour
                },
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn blit_mask_karaoke_clipped(
    bitmap: &mut Bitmap,
    mask: &CoverageMask,
    x: i32,
    y: i32,
    primary: Rgba,
    secondary: Rgba,
    split_x: f32,
    clip: Option<ClipRect>,
    scale_x: f32,
    scale_y: f32,
) {
    let width = mask.width as i32;
    let height = mask.height as i32;
    let mut index = 0usize;
    for row in 0..height {
        let py = y + row;
        if py < 0 || py >= bitmap.height as i32 {
            index += width as usize;
            continue;
        }
        for col in 0..width {
            let coverage = mask.data[index] as u16;
            index += 1;
            if coverage == 0 {
                continue;
            }
            let px = x + col;
            if px < 0 || px >= bitmap.width as i32 {
                continue;
            }
            if let Some(c) = clip {
                if !c.allows_pixel(px, py, scale_x, scale_y) {
                    continue;
                }
            }
            let colour = if (px as f32 + 0.5) <= split_x {
                primary
            } else {
                secondary
            };
            if colour.a == 0 {
                continue;
            }
            bitmap.blend(
                px,
                py,
                Rgba {
                    a: ((coverage * colour.a as u16 + 127) / 255) as u8,
                    ..colour
                },
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn blit_color_clipped(
    bitmap: &mut Bitmap,
    image: &ColorGlyph,
    x: i32,
    y: i32,
    alpha_scale: u8,
    options: &SubtitleRenderOptions,
    clip: Option<ClipRect>,
    scale_x: f32,
    scale_y: f32,
) {
    if alpha_scale == 0 {
        return;
    }
    let width = image.width as i32;
    let height = image.height as i32;
    let mut index = 0usize;
    for row in 0..height {
        let py = y + row;
        for col in 0..width {
            let alpha = image.rgba[index + 3] as u16;
            if alpha > 0 {
                let px = x + col;
                let allowed = clip
                    .map(|c| c.allows_pixel(px, py, scale_x, scale_y))
                    .unwrap_or(true);
                if allowed {
                    let colour = scale_rgba_for_hdr(
                        Rgba::with_alpha(
                            image.rgba[index],
                            image.rgba[index + 1],
                            image.rgba[index + 2],
                            ((alpha * alpha_scale as u16 + 127) / 255) as u8,
                        ),
                        options,
                    );
                    bitmap.blend(px, py, colour);
                }
            }
            index += 4;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn fill_rect_clipped(
    bitmap: &mut Bitmap,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    colour: Rgba,
    clip: Option<ClipRect>,
    scale_x: f32,
    scale_y: f32,
) {
    if colour.a == 0 || width == 0 || height == 0 {
        return;
    }
    let x0 = x.max(0);
    let y0 = y.max(0);
    let x1 = (x + width as i32).min(bitmap.width as i32);
    let y1 = (y + height as i32).min(bitmap.height as i32);
    for py in y0..y1 {
        for px in x0..x1 {
            if let Some(c) = clip {
                if !c.allows_pixel(px, py, scale_x, scale_y) {
                    continue;
                }
            }
            bitmap.blend(px, py, colour);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elliptical_dilation_expands_single_pixel_into_disc() {
        let mask = CoverageMask {
            width: 1,
            height: 1,
            data: vec![255],
        };
        let (dilated, pad_x, pad_y) = dilate_elliptical_mask(&mask, 2.0, 2.0);
        assert_eq!((pad_x, pad_y), (2, 2));
        assert_eq!((dilated.width, dilated.height), (5, 5));
        // Center and cardinal neighbors at radius 2 are full coverage; corners at sqrt(8) > 2.5 are 0.
        assert_eq!(dilated.data[2 * 5 + 2], 255);
        assert_eq!(dilated.data[2], 255);
        assert_eq!(dilated.data[0], 0);
    }

    #[test]
    fn gaussian_blur_softens_hard_impulse_preserving_energy() {
        let mask = CoverageMask {
            width: 3,
            height: 3,
            data: vec![0, 0, 0, 0, 255, 0, 0, 0, 0],
        };
        let (blurred, rx, ry) = gaussian_blur_mask(&mask, 1.0);
        assert!(rx >= 1 && ry >= 1);
        let center_idx = ((1 + ry) * blurred.width + (1 + rx)) as usize;
        let center = blurred.data[center_idx];
        assert!(center > 0 && center < 255, "center should soften: {center}");
        let neighbor = blurred.data[center_idx + 1];
        assert!(neighbor > 0 && neighbor < center);
    }

    #[test]
    fn family_resolution_accepts_comma_list_unicode_case_and_returns_canonical_name() {
        std::env::set_var("NOVA_MUTE", "1");
        let font_system = FontSystem::new();
        assert_eq!(resolve_family_name(&font_system, ""), None);
        let sample = font_system
            .db()
            .faces()
            .find(|face| !face.families.is_empty())
            .map(|face| (face.families[0].0.clone(), face.post_script_name.clone()));
        if let Some((canonical, ps_name)) = sample {
            let list = format!("No Such Font Anywhere, {}", canonical.to_uppercase());
            let resolved = resolve_family_name(&font_system, &list);
            assert!(
                resolved.is_some(),
                "expected installed face {canonical:?} to resolve"
            );
            if !ps_name.is_empty() {
                let ps_resolved = resolve_family_name(&font_system, &ps_name.to_lowercase())
                    .expect("postscript lookup");
                let exists = font_system
                    .db()
                    .faces()
                    .any(|f| f.families.iter().any(|(fam, _)| fam == &ps_resolved));
                assert!(exists, "resolved name {ps_resolved:?} must be canonical");
            }
        }
    }
}

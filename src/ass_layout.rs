//! UI-free ASS layout and font fallback.
//!
//! GPUI 0.2's `TextSystem::new` is crate-private and its Windows backend needs
//! DirectX setup, so this module uses the already-locked `fontdb` and `rustybuzz`
//! crates. `unicode-segmentation` keeps fallback selection on grapheme boundaries.
//!
//! The later GPUI overlay can build this plan in prepaint, then re-shape each
//! planned text run through `Window::text_system()` to obtain GPUI font/glyph
//! IDs. Planned origins, clipping, rotation, colours and border passes remain
//! under Nova's control; no pixels are written into decoded video frames.

use std::collections::HashSet;
use std::path::Path;

use fontdb::{Database, Family, Query, Source, Style as FontStyle, Weight, ID};
use rustybuzz::{Direction, Face, Feature, UnicodeBuffer};
use unicode_segmentation::UnicodeSegmentation;

use crate::ass::{AssColor, AssDocument, AssEvent, AssStyle};

const DEFAULT_FONT: &str = "Segoe UI";
const FALLBACK_FONTS: &[&str] = &[
    DEFAULT_FONT,
    "Segoe UI Emoji",
    "Segoe UI Symbol",
    "Arial",
    "Microsoft YaHei",
    "Yu Gothic",
    "Meiryo",
    "Noto Sans",
    "DejaVu Sans",
];

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RenderTarget {
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RenderFont {
    pub family: String,
    pub postscript_name: String,
    pub weight: u16,
    pub italic: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FontRequest {
    pub family: String,
    pub size: f64,
    pub bold: bool,
    pub italic: bool,
}

impl FontRequest {
    fn from_style(style: &AssStyle) -> Self {
        Self {
            family: if style.font_name.trim().is_empty() {
                DEFAULT_FONT.to_owned()
            } else {
                style.font_name.trim().to_owned()
            },
            size: if style.font_size.is_finite() {
                style.font_size.max(0.0)
            } else {
                0.0
            },
            bold: style.bold,
            italic: style.italic,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ShapedGlyph {
    pub id: u32,
    /// UTF-8 byte offset within `ShapedRun::text`.
    pub cluster: u32,
    pub x_advance: f64,
    pub y_advance: f64,
    pub x_offset: f64,
    pub y_offset: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ShapedRun {
    pub text: String,
    pub font: RenderFont,
    pub ascent: f64,
    pub descent: f64,
    pub line_gap: f64,
    pub glyphs: Vec<ShapedGlyph>,
}

/// Headless shaping boundary. Production uses `SystemTextShaping`; tests can
/// inject fixed metrics for deterministic golden plans.
pub trait TextShaping {
    fn shape(&self, text: &str, request: &FontRequest) -> Vec<ShapedRun>;
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlannedGlyph {
    pub id: u32,
    pub cluster: u32,
    /// Baseline position relative to the containing run origin, before rotation.
    pub position: Point,
    pub advance: Point,
    pub offset: Point,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GlyphRun {
    pub text: String,
    pub font: RenderFont,
    pub font_size: f64,
    pub ascent: f64,
    pub descent: f64,
    pub origin: Point,
    pub rotation_degrees: f64,
    pub rotation_origin: Point,
    /// Percent values from the resolved ASS style.
    pub scale_x: f64,
    pub scale_y: f64,
    pub spacing: f64,
    pub color: AssColor,
    pub outline_color: AssColor,
    pub back_color: AssColor,
    pub border_style: u8,
    pub outline: f64,
    pub shadow: f64,
    pub underline: bool,
    pub strike_out: bool,
    pub glyphs: Vec<PlannedGlyph>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Margins {
    pub left: f64,
    pub right: f64,
    pub vertical: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlannedEvent {
    pub source_index: usize,
    pub layer: i32,
    pub alignment: u8,
    pub margins: Margins,
    pub anchor: Point,
    pub bounds: Rect,
    /// Target-video clip. Future ASS `\clip` support can intersect this rectangle.
    pub clip: Option<Rect>,
    pub runs: Vec<GlyphRun>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RenderPlan {
    pub target: RenderTarget,
    /// Paint order: lower ASS layers first, then source order.
    pub events: Vec<PlannedEvent>,
}

impl RenderPlan {
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }
}

#[derive(Debug, Clone)]
struct ResolvedFace {
    id: ID,
    font: RenderFont,
}

fn source_path(source: &Source) -> Option<&Path> {
    match source {
        Source::File(path) | Source::SharedFile(path, _) => Some(path),
        Source::Binary(_) => None,
    }
}

fn font_style_key(style: FontStyle) -> u8 {
    match style {
        FontStyle::Normal => 0,
        FontStyle::Italic => 1,
        FontStyle::Oblique => 2,
    }
}

#[derive(Debug, Clone)]
pub struct FontCatalog {
    database: Database,
}

impl FontCatalog {
    pub fn system() -> Self {
        let mut loaded = Database::new();
        loaded.load_system_fonts();
        let mut faces: Vec<_> = loaded.faces().cloned().collect();
        faces.sort_by(|left, right| {
            left.families
                .first()
                .map(|(name, _)| name)
                .cmp(&right.families.first().map(|(name, _)| name))
                .then_with(|| left.post_script_name.cmp(&right.post_script_name))
                .then_with(|| font_style_key(left.style).cmp(&font_style_key(right.style)))
                .then_with(|| left.weight.cmp(&right.weight))
                .then_with(|| source_path(&left.source).cmp(&source_path(&right.source)))
                .then_with(|| left.index.cmp(&right.index))
        });
        let mut database = Database::new();
        database.set_sans_serif_family(DEFAULT_FONT);
        for face in faces {
            database.push_face_info(face);
        }
        Self { database }
    }

    pub fn from_database(database: Database) -> Self {
        Self { database }
    }

    /// Resolve a requested face, then the Windows-oriented fallback stack.
    pub fn resolve(&self, request: &FontRequest) -> Option<RenderFont> {
        self.candidates(request)
            .into_iter()
            .next()
            .map(|face| face.font)
    }

    fn candidates(&self, request: &FontRequest) -> Vec<ResolvedFace> {
        let mut families = Vec::with_capacity(FALLBACK_FONTS.len() + 1);
        families.push(request.family.as_str());
        families.extend(FALLBACK_FONTS.iter().copied());
        let mut faces = Vec::new();
        let mut seen = HashSet::new();
        for family in families {
            let Some(id) = self.query_family(family, request) else {
                continue;
            };
            if !seen.insert(id) {
                continue;
            }
            if let Some(face) = self.database.face(id) {
                let Some(family) = face.families.first() else {
                    continue;
                };
                faces.push(ResolvedFace {
                    id,
                    font: RenderFont {
                        family: family.0.clone(),
                        postscript_name: face.post_script_name.clone(),
                        weight: face.weight.0,
                        italic: matches!(face.style, FontStyle::Italic | FontStyle::Oblique),
                    },
                });
            }
        }
        faces
    }

    fn query_family(&self, requested: &str, request: &FontRequest) -> Option<ID> {
        let mut names: Vec<_> = self
            .database
            .faces()
            .flat_map(|face| face.families.iter().map(|(name, _)| name.clone()))
            .filter(|name| name.eq_ignore_ascii_case(requested))
            .collect();
        names.sort();
        names.dedup();
        let family = names.first()?;
        let families = [Family::Name(family)];
        self.database.query(&Query {
            families: &families,
            weight: if request.bold {
                Weight::BOLD
            } else {
                Weight::NORMAL
            },
            stretch: fontdb::Stretch::Normal,
            style: if request.italic {
                FontStyle::Italic
            } else {
                FontStyle::Normal
            },
        })
    }

    fn supports(&self, id: ID, text: &str) -> bool {
        self.database
            .with_face_data(id, |data, index| {
                let Some(face) = Face::from_slice(data, index) else {
                    return false;
                };
                text.chars().all(|character| {
                    character.is_control()
                        || matches!(character, '\u{200c}' | '\u{200d}' | '\u{fe0e}' | '\u{fe0f}')
                        || ('\u{e0100}'..='\u{e01ef}').contains(&character)
                        || face.glyph_index(character).is_some()
                })
            })
            .unwrap_or(false)
    }

    fn shape_face(&self, id: ID, text: &str, request: &FontRequest) -> Option<ShapedRun> {
        let face_info = self.database.face(id)?;
        let font = RenderFont {
            family: face_info.families.first()?.0.clone(),
            postscript_name: face_info.post_script_name.clone(),
            weight: face_info.weight.0,
            italic: matches!(face_info.style, FontStyle::Italic | FontStyle::Oblique),
        };
        self.database
            .with_face_data(id, |data, index| {
                let face = Face::from_slice(data, index)?;
                let units_per_em = face.units_per_em();
                if units_per_em <= 0 || request.size <= 0.0 {
                    return None;
                }
                let mut buffer = UnicodeBuffer::new();
                for (offset, character) in text.char_indices() {
                    buffer.add(character, offset as u32);
                }
                buffer.set_cluster_level(rustybuzz::BufferClusterLevel::MonotoneGraphemes);
                buffer.guess_segment_properties();
                if buffer.direction() == Direction::Invalid {
                    buffer.set_direction(Direction::LeftToRight);
                }
                let glyphs = rustybuzz::shape(&face, &[] as &[Feature], buffer);
                let scale = request.size / units_per_em as f64;
                let ascent = face.ascender() as f64 * scale;
                let descent = -face.descender() as f64 * scale;
                let line_gap = face.line_gap() as f64 * scale;
                let shaped = glyphs
                    .glyph_infos()
                    .iter()
                    .zip(glyphs.glyph_positions())
                    .map(|(info, position)| ShapedGlyph {
                        id: info.glyph_id,
                        cluster: info.cluster,
                        x_advance: position.x_advance as f64 * scale,
                        y_advance: position.y_advance as f64 * scale,
                        x_offset: position.x_offset as f64 * scale,
                        y_offset: position.y_offset as f64 * scale,
                    })
                    .collect();
                Some(ShapedRun {
                    text: text.to_owned(),
                    font,
                    ascent,
                    descent,
                    line_gap,
                    glyphs: shaped,
                })
            })
            .flatten()
    }
}

#[derive(Debug, Clone)]
pub struct SystemTextShaping {
    catalog: FontCatalog,
}

impl SystemTextShaping {
    pub fn new() -> Self {
        Self {
            catalog: FontCatalog::system(),
        }
    }

    pub fn with_catalog(catalog: FontCatalog) -> Self {
        Self { catalog }
    }
}

impl Default for SystemTextShaping {
    fn default() -> Self {
        Self::new()
    }
}

impl TextShaping for SystemTextShaping {
    fn shape(&self, text: &str, request: &FontRequest) -> Vec<ShapedRun> {
        if text.is_empty() {
            return Vec::new();
        }
        let candidates = self.catalog.candidates(request);
        if candidates.is_empty() {
            return vec![synthetic_run(text, request)];
        }

        let mut groups: Vec<(ID, String)> = Vec::new();
        for grapheme in UnicodeSegmentation::graphemes(text, true) {
            let face = candidates
                .iter()
                .find(|face| self.catalog.supports(face.id, grapheme))
                .unwrap_or(&candidates[0]);
            if let Some((id, group)) = groups.last_mut() {
                if *id == face.id {
                    group.push_str(grapheme);
                    continue;
                }
            }
            groups.push((face.id, grapheme.to_owned()));
        }

        let mut runs = Vec::with_capacity(groups.len());
        for (id, group) in groups {
            if let Some(run) = self.catalog.shape_face(id, &group, request) {
                runs.push(run);
            }
        }
        if runs.is_empty() {
            vec![synthetic_run(text, request)]
        } else {
            runs
        }
    }
}

fn synthetic_run(text: &str, request: &FontRequest) -> ShapedRun {
    let glyphs = text
        .char_indices()
        .map(|(offset, _)| ShapedGlyph {
            id: 0,
            cluster: offset as u32,
            x_advance: request.size * 0.6,
            y_advance: 0.0,
            x_offset: 0.0,
            y_offset: 0.0,
        })
        .collect();
    ShapedRun {
        text: text.to_owned(),
        font: RenderFont {
            family: if request.family.is_empty() {
                DEFAULT_FONT.to_owned()
            } else {
                request.family.clone()
            },
            postscript_name: String::new(),
            weight: if request.bold { 700 } else { 400 },
            italic: request.italic,
        },
        ascent: request.size * 0.8,
        descent: request.size * 0.2,
        line_gap: 0.0,
        glyphs,
    }
}

#[derive(Debug, Clone)]
struct StyledShapedRun {
    shaped: ShapedRun,
    style: AssStyle,
    width: f64,
}

#[derive(Debug, Clone)]
struct LayoutLine {
    runs: Vec<StyledShapedRun>,
    width: f64,
    ascent: f64,
    descent: f64,
    line_gap: f64,
}

impl LayoutLine {
    fn empty(style: &AssStyle, scale_y: f64) -> Self {
        let font_size = finite_nonnegative(style.font_size) * finite_scale(scale_y, style.scale_y);
        Self {
            runs: Vec::new(),
            width: 0.0,
            ascent: font_size * 0.8,
            descent: font_size * 0.2,
            line_gap: 0.0,
        }
    }

    fn push(&mut self, shaped: ShapedRun, style: AssStyle, scale_x: f64, scale_y: f64) {
        let scale_x = finite_scale(scale_x, style.scale_x);
        let scale_y = finite_scale(scale_y, style.scale_y);
        let mut width = 0.0;
        for (index, glyph) in shaped.glyphs.iter().enumerate() {
            width += glyph.x_advance * scale_x;
            if index + 1 < shaped.glyphs.len() {
                width += finite_nonnegative(style.spacing) * scale_x;
            }
        }
        self.ascent = self.ascent.max(shaped.ascent * scale_y);
        self.descent = self.descent.max(shaped.descent * scale_y);
        self.line_gap = self.line_gap.max(shaped.line_gap * scale_y);
        self.width += width;
        self.runs.push(StyledShapedRun {
            shaped,
            style,
            width,
        });
    }

    fn height(&self) -> f64 {
        self.ascent + self.descent + self.line_gap
    }
}

fn finite_scale(value: f64, percent: f64) -> f64 {
    if value.is_finite() && value > 0.0 && percent.is_finite() {
        value * percent / 100.0
    } else {
        1.0
    }
}

fn finite_nonnegative(value: f64) -> f64 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}

/// Build a deterministic overlay plan in target pixels. Invalid targets, invalid
/// script resolution and non-finite times produce an empty plan.
pub fn render_plan(
    document: &AssDocument,
    at_time: f64,
    target: RenderTarget,
    shaper: &dyn TextShaping,
) -> RenderPlan {
    let mut plan = RenderPlan {
        target,
        events: Vec::new(),
    };
    if !at_time.is_finite()
        || !target.width.is_finite()
        || !target.height.is_finite()
        || target.width <= 0.0
        || target.height <= 0.0
        || !document.script_info.play_res_x.is_finite()
        || !document.script_info.play_res_y.is_finite()
        || document.script_info.play_res_x <= 0.0
        || document.script_info.play_res_y <= 0.0
    {
        return plan;
    }
    let scale_x = target.width / document.script_info.play_res_x;
    let scale_y = target.height / document.script_info.play_res_y;
    if !scale_x.is_finite() || !scale_y.is_finite() || scale_x <= 0.0 || scale_y <= 0.0 {
        return plan;
    }
    let mut active: Vec<_> = document
        .events
        .iter()
        .enumerate()
        .filter(|(_, event)| event.start <= at_time && event.end > at_time)
        .collect();
    active.sort_by_key(|(index, event)| (event.layer, *index));
    for (source_index, event) in active {
        if let Some(planned) = plan_event(event, source_index, target, scale_x, scale_y, shaper) {
            plan.events.push(planned);
        }
    }
    plan
}

fn plan_event(
    event: &AssEvent,
    source_index: usize,
    target: RenderTarget,
    scale_x: f64,
    scale_y: f64,
    shaper: &dyn TextShaping,
) -> Option<PlannedEvent> {
    let base = event.runs.first()?.style.clone();
    let margins = Margins {
        left: finite_nonnegative(event.margin_left.unwrap_or(base.margin_left)) * scale_x,
        right: finite_nonnegative(event.margin_right.unwrap_or(base.margin_right)) * scale_x,
        vertical: finite_nonnegative(event.margin_vertical.unwrap_or(base.margin_vertical))
            * scale_y,
    };
    let lines = layout_lines(event, scale_x, scale_y, shaper);
    if lines.iter().all(|line| line.runs.is_empty()) {
        return None;
    }
    let block_width = lines.iter().map(|line| line.width).fold(0.0, f64::max);
    let block_height: f64 = lines.iter().map(LayoutLine::height).sum();
    let (horizontal, vertical) = alignment_factors(base.alignment);
    let available_width = (target.width - margins.left - margins.right).max(0.0);
    let available_height = (target.height - margins.vertical * 2.0).max(0.0);
    let anchor = event
        .runs
        .iter()
        .find_map(|run| run.position)
        .map(|point| Point {
            x: point.0 * scale_x,
            y: point.1 * scale_y,
        })
        .unwrap_or_else(|| {
            let x = match horizontal {
                0.0 => margins.left,
                0.5 => margins.left + available_width * 0.5,
                _ => target.width - margins.right,
            };
            let y = match vertical {
                0.0 => margins.vertical,
                0.5 => margins.vertical + available_height * 0.5,
                _ => target.height - margins.vertical,
            };
            Point { x, y }
        });
    let block_x = anchor.x - block_width * horizontal;
    let block_y = anchor.y - block_height * vertical;
    let mut runs = Vec::new();
    let mut line_y = block_y;
    for line in lines {
        let line_x = block_x + (block_width - line.width) * horizontal;
        let baseline = line_y + line.ascent;
        let line_height = line.height();
        let mut run_x = line_x;
        for styled in line.runs {
            let origin = Point {
                x: run_x,
                y: baseline,
            };
            let style_scale_x = finite_scale(scale_x, styled.style.scale_x);
            let style_scale_y = finite_scale(scale_y, styled.style.scale_y);
            let mut pen = 0.0;
            let mut glyphs = Vec::with_capacity(styled.shaped.glyphs.len());
            for (index, glyph) in styled.shaped.glyphs.iter().enumerate() {
                let offset = Point {
                    x: glyph.x_offset * style_scale_x,
                    y: glyph.y_offset * style_scale_y,
                };
                glyphs.push(PlannedGlyph {
                    id: glyph.id,
                    cluster: glyph.cluster,
                    position: Point {
                        x: pen + offset.x,
                        y: offset.y,
                    },
                    advance: Point {
                        x: glyph.x_advance * style_scale_x,
                        y: glyph.y_advance * style_scale_y,
                    },
                    offset,
                });
                pen += glyph.x_advance * style_scale_x;
                if index + 1 < styled.shaped.glyphs.len() {
                    pen += finite_nonnegative(styled.style.spacing) * style_scale_x;
                }
            }
            runs.push(GlyphRun {
                text: styled.shaped.text,
                font: styled.shaped.font,
                font_size: finite_nonnegative(styled.style.font_size) * scale_y,
                ascent: styled.shaped.ascent * style_scale_y,
                descent: styled.shaped.descent * style_scale_y,
                origin,
                rotation_degrees: if styled.style.angle.is_finite() {
                    styled.style.angle
                } else {
                    0.0
                },
                rotation_origin: anchor,
                scale_x: if styled.style.scale_x.is_finite() {
                    styled.style.scale_x
                } else {
                    100.0
                },
                scale_y: if styled.style.scale_y.is_finite() {
                    styled.style.scale_y
                } else {
                    100.0
                },
                spacing: finite_nonnegative(styled.style.spacing) * style_scale_x,
                color: styled.style.primary_color,
                outline_color: styled.style.outline_color,
                back_color: styled.style.back_color,
                border_style: styled.style.border_style,
                outline: finite_nonnegative(styled.style.outline) * scale_x,
                shadow: finite_nonnegative(styled.style.shadow) * scale_x,
                underline: styled.style.underline,
                strike_out: styled.style.strike_out,
                glyphs,
            });
            run_x += styled.width;
        }
        line_y += line_height;
    }
    let clip = Rect {
        x: 0.0,
        y: 0.0,
        width: target.width,
        height: target.height,
    };
    let bounds = run_bounds(&runs, &clip);
    Some(PlannedEvent {
        source_index,
        layer: event.layer,
        alignment: base.alignment,
        margins,
        anchor,
        bounds,
        clip: Some(clip),
        runs,
    })
}

fn layout_lines(
    event: &AssEvent,
    scale_x: f64,
    scale_y: f64,
    shaper: &dyn TextShaping,
) -> Vec<LayoutLine> {
    let base = event
        .runs
        .first()
        .map_or_else(AssStyle::default, |run| run.style.clone());
    let mut lines = vec![LayoutLine::empty(&base, scale_y)];
    for run in &event.runs {
        let normalized = normalize_newlines(&run.text);
        for (index, segment) in normalized.split('\n').enumerate() {
            if index > 0 {
                lines.push(LayoutLine::empty(&run.style, scale_y));
            }
            if segment.is_empty() {
                continue;
            }
            for shaped in shaper.shape(segment, &FontRequest::from_style(&run.style)) {
                lines.last_mut().expect("line list is never empty").push(
                    shaped,
                    run.style.clone(),
                    scale_x,
                    scale_y,
                );
            }
        }
    }
    lines
}

fn normalize_newlines(text: &str) -> String {
    if !text.contains(['\r', '\n']) {
        return text.to_owned();
    }
    text.replace("\r\n", "\n").replace('\r', "\n")
}

fn alignment_factors(alignment: u8) -> (f64, f64) {
    let horizontal = match alignment {
        1 | 4 | 7 => 0.0,
        2 | 5 | 8 => 0.5,
        _ => 1.0,
    };
    let vertical = match alignment {
        7..=9 => 0.0,
        4..=6 => 0.5,
        _ => 1.0,
    };
    (horizontal, vertical)
}

fn run_bounds(runs: &[GlyphRun], clip: &Rect) -> Rect {
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for run in runs {
        let ascent = run.ascent;
        let descent = run.descent;
        let mut local_min_x: f64 = 0.0;
        let mut local_max_x = run.spacing.max(0.0);
        let mut local_min_y = -ascent;
        let mut local_max_y = descent;
        for glyph in &run.glyphs {
            local_min_x = local_min_x.min(glyph.position.x);
            local_max_x = local_max_x.max(glyph.position.x + glyph.advance.x);
            local_min_y = local_min_y.min(glyph.position.y - ascent);
            local_max_y = local_max_y.max(glyph.position.y + descent);
        }
        let padding = run.outline.max(0.0) + run.shadow.max(0.0);
        let corners = [
            Point {
                x: local_min_x - padding,
                y: local_min_y - padding,
            },
            Point {
                x: local_max_x + padding,
                y: local_min_y - padding,
            },
            Point {
                x: local_max_x + padding,
                y: local_max_y + padding,
            },
            Point {
                x: local_min_x - padding,
                y: local_max_y + padding,
            },
        ];
        let radians = run.rotation_degrees.to_radians();
        let (sin, cos) = radians.sin_cos();
        for corner in corners {
            let point = rotate(
                Point {
                    x: run.origin.x + corner.x,
                    y: run.origin.y + corner.y,
                },
                run.rotation_origin,
                sin,
                cos,
            );
            min_x = min_x.min(point.x);
            min_y = min_y.min(point.y);
            max_x = max_x.max(point.x);
            max_y = max_y.max(point.y);
        }
    }
    if !min_x.is_finite() {
        return *clip;
    }
    Rect {
        x: min_x.max(clip.x),
        y: min_y.max(clip.y),
        width: (max_x.min(clip.x + clip.width) - min_x.max(clip.x)).max(0.0),
        height: (max_y.min(clip.y + clip.height) - min_y.max(clip.y)).max(0.0),
    }
}

fn rotate(point: Point, origin: Point, sin: f64, cos: f64) -> Point {
    let x = point.x - origin.x;
    let y = point.y - origin.y;
    Point {
        x: origin.x + x * cos - y * sin,
        y: origin.y + x * sin + y * cos,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use fontdb::{FaceInfo, Language, Style, Weight};

    use super::*;
    use crate::ass;

    const HEADER: &str = concat!(
        "[Script Info]\n",
        "PlayResX: 1920\n",
        "PlayResY: 1080\n",
        "[V4+ Styles]\n",
        "Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n",
        "Style: Default,Segoe UI,48,&H00FFFFFF&,&H000000FF&,&H00000000&,&H00000000&,0,0,0,0,100,100,0,0,1,2,0,2,10,10,10,1\n",
        "[Events]\n",
        "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    );

    struct FixedShaping;

    impl TextShaping for FixedShaping {
        fn shape(&self, text: &str, request: &FontRequest) -> Vec<ShapedRun> {
            vec![ShapedRun {
                text: text.to_owned(),
                font: RenderFont {
                    family: request.family.clone(),
                    postscript_name: format!("{}-Fixed", request.family),
                    weight: if request.bold { 700 } else { 400 },
                    italic: request.italic,
                },
                ascent: request.size * 0.8,
                descent: request.size * 0.2,
                line_gap: 0.0,
                glyphs: text
                    .char_indices()
                    .map(|(offset, character)| ShapedGlyph {
                        id: character as u32,
                        cluster: offset as u32,
                        x_advance: request.size * 0.5,
                        y_advance: 0.0,
                        x_offset: 0.0,
                        y_offset: 0.0,
                    })
                    .collect(),
            }]
        }
    }

    fn document_with_style(
        play_res_x: f64,
        play_res_y: f64,
        style: &str,
        event: &str,
    ) -> AssDocument {
        ass::parse(&format!(
            "[Script Info]\nPlayResX: {play_res_x}\nPlayResY: {play_res_y}\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: {style}\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n{event}"
        ))
    }

    #[test]
    fn golden_plan_scales_and_positions_bottom_center_text() {
        let document = ass::parse(&format!(
            "{HEADER}Dialogue: 0,0:00:00.00,0:00:01.00,Default,,,,,,Hi\n"
        ));
        let plan = render_plan(
            &document,
            0.5,
            RenderTarget {
                width: 960.0,
                height: 540.0,
            },
            &FixedShaping,
        );
        assert_eq!(plan.events.len(), 1);
        let event = &plan.events[0];
        assert_eq!(event.source_index, 0);
        assert_eq!(event.alignment, 2);
        assert_eq!(
            event.margins,
            Margins {
                left: 5.0,
                right: 5.0,
                vertical: 5.0
            }
        );
        assert_eq!(event.anchor, Point { x: 480.0, y: 535.0 });
        assert_eq!(
            event.clip,
            Some(Rect {
                x: 0.0,
                y: 0.0,
                width: 960.0,
                height: 540.0
            })
        );
        assert_eq!(event.runs.len(), 1);
        let run = &event.runs[0];
        assert_eq!(run.text, "Hi");
        assert_eq!(run.font.family, "Segoe UI");
        assert_eq!(run.font_size, 24.0);
        assert_eq!(run.origin, Point { x: 468.0, y: 530.2 });
        assert_eq!(run.outline, 1.0);
        assert_eq!(run.shadow, 0.0);
        assert_eq!(
            run.color,
            AssColor {
                r: 255,
                g: 255,
                b: 255,
                a: 255
            }
        );
        assert_eq!(
            run.outline_color,
            AssColor {
                r: 0,
                g: 0,
                b: 0,
                a: 255
            }
        );
        assert_eq!(
            run.back_color,
            AssColor {
                r: 0,
                g: 0,
                b: 0,
                a: 255
            }
        );
        assert_eq!(run.border_style, 1);
        assert_eq!(run.scale_x, 100.0);
        assert_eq!(run.scale_y, 100.0);
        assert_eq!(run.font.weight, 400);
        assert!(!run.font.italic);
        assert!(!run.underline);
        assert!(!run.strike_out);
        assert_eq!(run.glyphs.len(), 2);
        assert_eq!(run.glyphs[0].id, 'H' as u32);
        assert_eq!(run.glyphs[0].position, Point { x: 0.0, y: 0.0 });
        assert_eq!(run.glyphs[1].id, 'i' as u32);
        assert_eq!(run.glyphs[1].position, Point { x: 12.0, y: 0.0 });
        assert_eq!(run.glyphs[1].advance, Point { x: 12.0, y: 0.0 });
    }

    #[test]
    fn bold_italic_colours_and_decorations_survive_style_resolution() {
        let document = document_with_style(
            200.0,
            100.0,
            "Default,Segoe UI,20,&H80FF0000&,&H000000FF&,&H4000FF00&,&H20FFFFFF&,-1,-1,-1,-1,100,100,0,0,1,4,3,2,10,10,10,1",
            "Dialogue: 0,0:00:00.00,0:00:01.00,Default,,,,,,X",
        );
        let plan = render_plan(
            &document,
            0.5,
            RenderTarget {
                width: 400.0,
                height: 200.0,
            },
            &FixedShaping,
        );
        let run = &plan.events[0].runs[0];
        assert_eq!(run.font.weight, 700);
        assert!(run.font.italic);
        assert_eq!(run.font_size, 40.0);
        assert_eq!(
            run.color,
            AssColor {
                r: 0,
                g: 0,
                b: 255,
                a: 127
            }
        );
        assert_eq!(
            run.outline_color,
            AssColor {
                r: 0,
                g: 255,
                b: 0,
                a: 191
            }
        );
        assert_eq!(
            run.back_color,
            AssColor {
                r: 255,
                g: 255,
                b: 255,
                a: 223
            }
        );
        assert_eq!(run.outline, 8.0);
        assert_eq!(run.shadow, 6.0);
        assert!(run.underline);
        assert!(run.strike_out);
    }

    #[test]
    fn unicode_crlf_and_empty_text_have_deterministic_plans() {
        let text = concat!(
            "\u{feff}[Script Info]\r\n",
            "PlayResX: 200\r\n",
            "PlayResY: 100\r\n",
            "[Events]\r\n",
            "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\n",
            "Dialogue: 0,0:00:00.00,0:00:01.00,Missing,,0,0,0,,é中😀\\Nnext\r\n",
            "Dialogue: 1,0:00:00.00,0:00:01.00,Missing,,0,0,0,,\r\n",
        );
        let document = ass::parse(text);
        let plan = render_plan(
            &document,
            0.5,
            RenderTarget {
                width: 200.0,
                height: 100.0,
            },
            &FixedShaping,
        );
        assert_eq!(plan.events.len(), 1);
        let runs = &plan.events[0].runs;
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].text, "é中😀");
        assert_eq!(runs[1].text, "next");
        assert_eq!(
            runs[0]
                .glyphs
                .iter()
                .map(|glyph| (glyph.id, glyph.cluster))
                .collect::<Vec<_>>(),
            vec![('é' as u32, 0), ('中' as u32, 2), ('😀' as u32, 5)]
        );
        assert_eq!(
            runs[1]
                .glyphs
                .iter()
                .map(|glyph| (glyph.id, glyph.cluster))
                .collect::<Vec<_>>(),
            vec![
                ('n' as u32, 0),
                ('e' as u32, 1),
                ('x' as u32, 2),
                ('t' as u32, 3)
            ]
        );
        assert_eq!(runs[0].font.family, "Segoe UI");
        assert!(runs[1].origin.y > runs[0].origin.y);

        let mut document = document;
        document.events[0].runs.truncate(1);
        document.events[0].runs[0].text = "a\r\nb\rc".to_owned();
        let plan = render_plan(
            &document,
            0.5,
            RenderTarget {
                width: 200.0,
                height: 100.0,
            },
            &FixedShaping,
        );
        assert_eq!(
            plan.events[0]
                .runs
                .iter()
                .map(|run| run.text.as_str())
                .collect::<Vec<_>>(),
            ["a", "b", "c"]
        );
    }

    #[test]
    fn missing_fonts_fall_back_and_an_empty_catalog_is_safe() {
        let mut database = Database::new();
        for (style, weight) in [
            (Style::Normal, Weight::NORMAL),
            (Style::Normal, Weight::BOLD),
            (Style::Italic, Weight::BOLD),
        ] {
            database.push_face_info(FaceInfo {
                id: ID::dummy(),
                source: Source::Binary(Arc::new(Vec::<u8>::new())),
                index: 0,
                families: vec![(DEFAULT_FONT.to_owned(), Language::Unknown)],
                post_script_name: format!("SegoeUI-{style:?}-{weight:?}"),
                style,
                weight,
                stretch: fontdb::Stretch::Normal,
                monospaced: false,
            });
        }
        let catalog = FontCatalog::from_database(database);
        let resolved = catalog
            .resolve(&FontRequest {
                family: "No Such Font".to_owned(),
                size: 20.0,
                bold: true,
                italic: true,
            })
            .expect("Segoe UI fallback");
        assert_eq!(resolved.family, DEFAULT_FONT);
        assert_eq!(resolved.weight, 700);
        assert!(resolved.italic);

        let shaper = SystemTextShaping::with_catalog(FontCatalog::from_database(Database::new()));
        let document = document_with_style(
            200.0,
            100.0,
            "Default,Segoe UI,20,&H00FFFFFF&,&H000000FF&,&H00000000&,&H00000000&,0,0,0,0,100,100,0,0,1,0,0,2,0,0,0,1",
            "Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,A",
        );
        let plan = render_plan(
            &document,
            0.5,
            RenderTarget {
                width: 200.0,
                height: 100.0,
            },
            &shaper,
        );
        assert_eq!(plan.events.len(), 1);
        assert_eq!(plan.events[0].runs[0].font.family, DEFAULT_FONT);
        assert_eq!(plan.events[0].runs[0].glyphs[0].id, 0);
        assert!(plan.events[0].runs[0].glyphs[0].advance.x.is_finite());
    }

    #[test]
    fn unknown_styles_use_the_segoe_default() {
        let document = ass::parse(concat!(
            "[Script Info]\n",
            "PlayResX: 200\n",
            "PlayResY: 100\n",
            "[Events]\n",
            "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
            "Dialogue: 0,0:00:00.00,0:00:01.00,Missing,,0,0,0,,x\n",
        ));
        assert_eq!(document.events[0].runs[0].style.name, "Default");
        assert_eq!(document.events[0].runs[0].style.font_name, DEFAULT_FONT);
        let plan = render_plan(
            &document,
            0.5,
            RenderTarget {
                width: 200.0,
                height: 100.0,
            },
            &FixedShaping,
        );
        assert_eq!(plan.events[0].runs[0].font.family, DEFAULT_FONT);
    }

    #[test]
    fn overlapping_events_follow_layer_then_source_order() {
        let document = ass::parse(&format!(
            "{HEADER}\
             Dialogue: 3,0:00:00.00,0:00:10.00,Default,,0,0,0,,long\n\
             Dialogue: 1,0:00:01.00,0:00:02.00,Default,,0,0,0,,short\n\
             Dialogue: 2,0:00:01.00,0:00:04.00,Default,,0,0,0,,tie\n"
        ));
        let plan = render_plan(
            &document,
            1.5,
            RenderTarget {
                width: 960.0,
                height: 540.0,
            },
            &FixedShaping,
        );
        assert_eq!(
            plan.events
                .iter()
                .map(|event| event.source_index)
                .collect::<Vec<_>>(),
            [1, 2, 0]
        );
        assert_eq!(
            plan.events
                .iter()
                .map(|event| event.runs[0].text.as_str())
                .collect::<Vec<_>>(),
            ["short", "tie", "long"]
        );
    }

    #[test]
    fn position_rotation_scale_and_border_overrides_reach_the_plan() {
        let document = document_with_style(
            200.0,
            100.0,
            "Default,Segoe UI,20,&H00FFFFFF&,&H000000FF&,&H00000000&,&H00000000&,0,0,0,0,100,100,0,0,1,0,0,2,0,0,0,1",
            "Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,{\\an8\\pos(100,50)\\fscx50\\fscy200\\frz15\\bord3\\shad4}X",
        );
        let plan = render_plan(
            &document,
            0.5,
            RenderTarget {
                width: 400.0,
                height: 200.0,
            },
            &FixedShaping,
        );
        let event = &plan.events[0];
        assert_eq!(event.alignment, 8);
        assert_eq!(event.anchor, Point { x: 200.0, y: 100.0 });
        let run = &event.runs[0];
        assert_eq!(run.origin, Point { x: 195.0, y: 164.0 });
        assert_eq!(run.rotation_degrees, 15.0);
        assert_eq!(run.rotation_origin, Point { x: 200.0, y: 100.0 });
        assert_eq!(run.scale_x, 50.0);
        assert_eq!(run.scale_y, 200.0);
        assert_eq!(run.outline, 6.0);
        assert_eq!(run.shadow, 8.0);
        assert_eq!(run.glyphs[0].advance, Point { x: 10.0, y: 0.0 });
        assert!(event.bounds.width > 0.0 && event.bounds.height > 0.0);
    }

    #[test]
    fn all_numpad_alignments_and_margins_are_golden() {
        for alignment in 1..=9 {
            let document = document_with_style(
                200.0,
                100.0,
                &format!("Default,Segoe UI,20,&H00FFFFFF&,&H000000FF&,&H00000000&,&H00000000&,0,0,0,0,100,100,0,0,1,0,0,{alignment},10,10,10,1"),
                "Dialogue: 0,0:00:00.00,0:00:01.00,Default,,,,,,X",
            );
            let plan = render_plan(
                &document,
                0.5,
                RenderTarget {
                    width: 200.0,
                    height: 100.0,
                },
                &FixedShaping,
            );
            let expected = match alignment {
                1 => (10.0, 86.0),
                2 => (95.0, 86.0),
                3 => (180.0, 86.0),
                4 => (10.0, 56.0),
                5 => (95.0, 56.0),
                6 => (180.0, 56.0),
                7 => (10.0, 26.0),
                8 => (95.0, 26.0),
                _ => (180.0, 26.0),
            };
            assert_eq!(
                plan.events[0].runs[0].origin,
                Point {
                    x: expected.0,
                    y: expected.1
                },
                "an{alignment}"
            );
        }
    }

    #[test]
    fn non_uniform_target_scaling_and_letter_spacing_are_applied_once() {
        let document = document_with_style(
            200.0,
            100.0,
            "Default,Segoe UI,20,&H00FFFFFF&,&H000000FF&,&H00000000&,&H00000000&,0,0,0,0,100,100,4,0,1,0,0,2,0,0,0,1",
            "Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,{\\fscx50}AB",
        );
        let plan = render_plan(
            &document,
            0.5,
            RenderTarget {
                width: 400.0,
                height: 100.0,
            },
            &FixedShaping,
        );
        let run = &plan.events[0].runs[0];
        assert_eq!(run.font_size, 20.0);
        assert_eq!(run.spacing, 4.0);
        assert_eq!(run.glyphs[0].advance.x, 10.0);
        assert_eq!(run.glyphs[1].position.x, 14.0);
        assert_eq!(run.origin, Point { x: 188.0, y: 96.0 });
    }

    #[test]
    fn dialogue_margins_override_style_margins() {
        let document = document_with_style(
            200.0,
            100.0,
            "Default,Segoe UI,20,&H00FFFFFF&,&H000000FF&,&H00000000&,&H00000000&,0,0,0,0,100,100,0,0,1,0,0,2,10,10,10,1",
            "Dialogue: 0,0:00:00.00,0:00:01.00,Default,,20,30,40,,X",
        );
        let plan = render_plan(
            &document,
            0.5,
            RenderTarget {
                width: 400.0,
                height: 200.0,
            },
            &FixedShaping,
        );
        assert_eq!(
            plan.events[0].margins,
            Margins {
                left: 40.0,
                right: 60.0,
                vertical: 80.0
            }
        );
        assert_eq!(plan.events[0].anchor, Point { x: 190.0, y: 120.0 });
    }

    #[test]
    fn invalid_targets_and_times_return_empty_plans() {
        let document = ass::parse(&format!(
            "{HEADER}Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,X\n"
        ));
        for target in [
            RenderTarget {
                width: 0.0,
                height: 100.0,
            },
            RenderTarget {
                width: f64::NAN,
                height: 100.0,
            },
            RenderTarget {
                width: 100.0,
                height: f64::INFINITY,
            },
        ] {
            assert!(render_plan(&document, 0.5, target, &FixedShaping).is_empty());
        }
        assert!(render_plan(
            &document,
            f64::NAN,
            RenderTarget {
                width: 100.0,
                height: 100.0
            },
            &FixedShaping,
        )
        .is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn system_catalog_discovers_and_shapes_windows_fonts() {
        let catalog = FontCatalog::system();
        let request = FontRequest {
            family: DEFAULT_FONT.to_owned(),
            size: 24.0,
            bold: false,
            italic: false,
        };
        assert!(
            catalog.resolve(&request).is_some(),
            "Segoe UI was not discovered"
        );
        let shaper = SystemTextShaping::with_catalog(catalog);
        let runs = shaper.shape("Aé中😀", &request);
        assert!(!runs.is_empty());
        assert!(runs.iter().flat_map(|run| &run.glyphs).count() >= 4);
        assert!(runs.iter().flat_map(|run| &run.glyphs).all(|glyph| {
            glyph.x_advance.is_finite()
                && glyph.y_advance.is_finite()
                && glyph.x_offset.is_finite()
                && glyph.y_offset.is_finite()
        }));
    }
}

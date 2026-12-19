//! Production ASS/SSA inline override-tag parser and time-evaluator.
//!
//! Supported override tags:
//! - Alignment: `\an1`–`\an9`, legacy SSA `\a1`–`\a11`
//! - Positioning & motion: `\pos(x,y)`, `\move(x1,y1,x2,y2[,t1,t2])`
//! - Font: `\fn`, `\fs`, `\b` (boolean or numeric weight), `\i`, `\u`, `\s`
//! - Colours & alpha: `\c`/`\1c`, `\2c`, `\3c`, `\4c`, `\alpha`, `\1a`, `\2a`, `\3a`, `\4a`
//! - Border, shadow & blur: `\bord`, `\xbord`, `\ybord`, `\shad`, `\xshad`, `\yshad`, `\blur`, `\be`
//! - Fades: `\fad(in,out)`, `\fade(a1,a2,a3,t1,t2,t3,t4)`
//! - Time-interpolated transforms: `\t([t1,t2,][accel,]\tags...)`
//! - Karaoke timing: `\k`, `\kf`/`\K`, `\ko`
//! - Rectangular clipping: `\clip(x1,y1,x2,y2)`, `\iclip(x1,y1,x2,y2)`
//! - Vector drawings: `\p<scale>`, `\pbo<offset>` with command parsing & bounding
//! - Reset & whitespace: `\r` / `\rStyleName`, `\N`/`\n`, `\h`

use crate::model::{Alignment, Rgba, Style};

#[cfg(test)]
use crate::fuzz_harness as harness;

/// Linear movement between two script-space points (`\move`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MoveEffect {
    pub x1: f32,
    pub y1: f32,
    pub x2: f32,
    pub y2: f32,
    pub t1_ms: Option<f64>,
    pub t2_ms: Option<f64>,
}

impl MoveEffect {
    /// Evaluate the interpolated `(x, y)` position at cue-relative `t_ms`.
    pub fn position_at(&self, t_ms: f64, duration_ms: f64) -> (f32, f32) {
        let start = self.t1_ms.unwrap_or(0.0);
        let end = self.t2_ms.unwrap_or(duration_ms.max(start));
        let frac = if end <= start {
            if t_ms >= end {
                1.0
            } else {
                0.0
            }
        } else {
            ((t_ms - start) / (end - start)).clamp(0.0, 1.0)
        } as f32;
        (
            self.x1 + (self.x2 - self.x1) * frac,
            self.y1 + (self.y2 - self.y1) * frac,
        )
    }
}

/// Cue-level alpha fade (`\fad` or `\fade`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FadeEffect {
    /// `\fad(fade_in_ms, fade_out_ms)`: ramps alpha 0 -> 1 over `[0, in]` and
    /// 1 -> 0 over `[duration - out, duration]`.
    Simple { fade_in_ms: f64, fade_out_ms: f64 },
    /// `\fade(a1, a2, a3, t1, t2, t3, t4)` where `a1..a3` are ASS inverted
    /// alphas (`0` = opaque, `255` = transparent).
    Complex {
        a1: u8,
        a2: u8,
        a3: u8,
        t1_ms: f64,
        t2_ms: f64,
        t3_ms: f64,
        t4_ms: f64,
    },
}

impl FadeEffect {
    /// Opacity multiplier in `[0.0, 1.0]` at cue-relative `t_ms`.
    pub fn opacity_at(&self, t_ms: f64, duration_ms: f64) -> f32 {
        match *self {
            Self::Simple {
                fade_in_ms,
                fade_out_ms,
            } => {
                let mut alpha = 1.0f64;
                if fade_in_ms > 0.0 && t_ms < fade_in_ms {
                    alpha = alpha.min((t_ms / fade_in_ms).clamp(0.0, 1.0));
                }
                if fade_out_ms > 0.0 && duration_ms > 0.0 {
                    let out_start = (duration_ms - fade_out_ms).max(0.0);
                    if t_ms > out_start {
                        alpha = alpha.min(((duration_ms - t_ms) / fade_out_ms).clamp(0.0, 1.0));
                    }
                }
                alpha.clamp(0.0, 1.0) as f32
            }
            Self::Complex {
                a1,
                a2,
                a3,
                t1_ms,
                t2_ms,
                t3_ms,
                t4_ms,
            } => {
                let ass_alpha = if t_ms <= t1_ms {
                    a1 as f64
                } else if t_ms < t2_ms && t2_ms > t1_ms {
                    let p = (t_ms - t1_ms) / (t2_ms - t1_ms);
                    a1 as f64 + (a2 as f64 - a1 as f64) * p
                } else if t_ms <= t3_ms {
                    a2 as f64
                } else if t_ms < t4_ms && t4_ms > t3_ms {
                    let p = (t_ms - t3_ms) / (t4_ms - t3_ms);
                    a2 as f64 + (a3 as f64 - a2 as f64) * p
                } else {
                    a3 as f64
                };
                (1.0 - (ass_alpha / 255.0)).clamp(0.0, 1.0) as f32
            }
        }
    }
}

/// Rectangular clip region in PlayRes script coordinates (`\clip` / `\iclip`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClipRect {
    pub x1: f32,
    pub y1: f32,
    pub x2: f32,
    pub y2: f32,
    /// `false` for `\clip` (keep inside), `true` for `\iclip` (exclude inside).
    pub inverse: bool,
}

impl ClipRect {
    pub fn normalized(self) -> Self {
        Self {
            x1: self.x1.min(self.x2),
            y1: self.y1.min(self.y2),
            x2: self.x1.max(self.x2),
            y2: self.y1.max(self.y2),
            inverse: self.inverse,
        }
    }

    pub fn lerp(self, other: Self, t: f32) -> Self {
        let t = t.clamp(0.0, 1.0);
        Self {
            x1: self.x1 + (other.x1 - self.x1) * t,
            y1: self.y1 + (other.y1 - self.y1) * t,
            x2: self.x2 + (other.x2 - self.x2) * t,
            y2: self.y2 + (other.y2 - self.y2) * t,
            inverse: other.inverse,
        }
    }

    /// Test whether a canvas pixel `(px, py)` passes this clip after scaling from
    /// script space by `(scale_x, scale_y)`.
    pub fn allows_pixel(&self, px: i32, py: i32, scale_x: f32, scale_y: f32) -> bool {
        let rect = self.normalized();
        let x = px as f32 + 0.5;
        let y = py as f32 + 0.5;
        let inside = x >= rect.x1 * scale_x
            && x <= rect.x2 * scale_x
            && y >= rect.y1 * scale_y
            && y <= rect.y2 * scale_y;
        if self.inverse {
            !inside
        } else {
            inside
        }
    }
}

/// Karaoke highlight style (`\k`, `\kf`/`\K`, `\ko`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KaraokeMode {
    /// `\k`: instant switch from secondary to primary colour at `start_ms`.
    Fill,
    /// `\kf` / `\K`: smooth left-to-right sweep across `[start_ms, start_ms + duration_ms]`.
    Sweep,
    /// `\ko`: outline appears at `start_ms`.
    Outline,
}

/// Karaoke syllable timing relative to the event's start time.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct KaraokeTiming {
    pub mode: KaraokeMode,
    pub start_ms: f64,
    pub duration_ms: f64,
}

impl KaraokeTiming {
    /// Highlight progress in `[0.0, 1.0]` at cue-relative `t_ms`.
    pub fn progress_at(&self, t_ms: f64) -> f32 {
        if t_ms < self.start_ms {
            return 0.0;
        }
        match self.mode {
            KaraokeMode::Fill | KaraokeMode::Outline => 1.0,
            KaraokeMode::Sweep => {
                if self.duration_ms <= 0.0 {
                    1.0
                } else {
                    ((t_ms - self.start_ms) / self.duration_ms).clamp(0.0, 1.0) as f32
                }
            }
        }
    }
}

/// Properties that can be interpolated by an ASS `\t(...)` transform.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TransformTarget {
    pub font_size: Option<f32>,
    pub colour: Option<Rgba>,
    pub secondary_colour: Option<Rgba>,
    pub outline_colour: Option<Rgba>,
    pub shadow_colour: Option<Rgba>,
    pub primary_alpha: Option<u8>,
    pub secondary_alpha: Option<u8>,
    pub outline_alpha: Option<u8>,
    pub shadow_alpha: Option<u8>,
    pub border_x: Option<f32>,
    pub border_y: Option<f32>,
    pub shadow_x: Option<f32>,
    pub shadow_y: Option<f32>,
    pub blur: Option<f32>,
    pub edge_blur: Option<f32>,
    pub clip: Option<ClipRect>,
}

/// Time-interpolated ASS transform (`\t([t1,t2,][accel,]\tags...)`).
#[derive(Clone, Debug, PartialEq)]
pub struct Transform {
    pub start_ms: Option<f64>,
    pub end_ms: Option<f64>,
    pub accel: f32,
    pub target: TransformTarget,
}

impl Transform {
    /// Interpolation factor in `[0.0, 1.0]` at cue-relative `t_ms`.
    pub fn progress_at(&self, t_ms: f64, duration_ms: f64) -> f32 {
        let t1 = self.start_ms.unwrap_or(0.0);
        let t2 = self.end_ms.unwrap_or(duration_ms.max(t1));
        let linear = if t2 <= t1 {
            if t_ms >= t2 {
                1.0
            } else {
                0.0
            }
        } else {
            ((t_ms - t1) / (t2 - t1)).clamp(0.0, 1.0)
        } as f32;
        let accel = if self.accel.is_finite() && self.accel > 0.0 {
            self.accel
        } else {
            1.0
        };
        linear.powf(accel).clamp(0.0, 1.0)
    }
}

/// One ASS `\p` vector drawing command.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum VectorCommand {
    MoveTo(f32, f32),
    MoveToNoClose(f32, f32),
    LineTo(f32, f32),
    CubicTo {
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        x3: f32,
        y3: f32,
    },
    BSplineTo(f32, f32),
    Close,
}

/// Parsed ASS vector drawing (`\p1`..`\pN`).
#[derive(Clone, Debug, PartialEq)]
pub struct VectorDrawing {
    /// Drawing scale exponent `n` where coordinates are divided by `2^(n - 1)`.
    pub scale: u8,
    /// Baseline vertical offset (`\pbo`).
    pub baseline_offset: f32,
    pub commands: Vec<VectorCommand>,
}

impl VectorDrawing {
    /// Coordinate scale divisor `2^(scale - 1)`.
    pub fn scale_divisor(&self) -> f32 {
        let shift = self.scale.saturating_sub(1).min(16) as u32;
        (1u32 << shift) as f32
    }

    /// Axis-aligned bounding box `(min_x, min_y, max_x, max_y)` in scaled script units.
    pub fn bounds(&self) -> Option<(f32, f32, f32, f32)> {
        let div = self.scale_divisor();
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        let mut any = false;

        let mut include = |x: f32, y: f32| {
            let sx = x / div;
            let sy = y / div;
            if sx.is_finite() && sy.is_finite() {
                any = true;
                min_x = min_x.min(sx);
                min_y = min_y.min(sy);
                max_x = max_x.max(sx);
                max_y = max_y.max(sy);
            }
        };

        for cmd in &self.commands {
            match *cmd {
                VectorCommand::MoveTo(x, y)
                | VectorCommand::MoveToNoClose(x, y)
                | VectorCommand::LineTo(x, y)
                | VectorCommand::BSplineTo(x, y) => include(x, y),
                VectorCommand::CubicTo {
                    x1,
                    y1,
                    x2,
                    y2,
                    x3,
                    y3,
                } => {
                    include(x1, y1);
                    include(x2, y2);
                    include(x3, y3);
                }
                VectorCommand::Close => {}
            }
        }

        any.then_some((min_x, min_y, max_x, max_y))
    }

    /// Flatten drawing commands into closed polygons in scaled script coordinates.
    pub fn flatten_polygons(&self) -> Vec<Vec<(f32, f32)>> {
        let div = self.scale_divisor();
        let mut polygons: Vec<Vec<(f32, f32)>> = Vec::new();
        let mut current: Vec<(f32, f32)> = Vec::new();
        let mut pen = (0.0f32, 0.0f32);

        for cmd in &self.commands {
            match *cmd {
                VectorCommand::MoveTo(x, y) | VectorCommand::MoveToNoClose(x, y) => {
                    if current.len() >= 3 {
                        polygons.push(std::mem::take(&mut current));
                    } else {
                        current.clear();
                    }
                    pen = (x / div, y / div);
                    current.push(pen);
                }
                VectorCommand::LineTo(x, y) | VectorCommand::BSplineTo(x, y) => {
                    pen = (x / div, y / div);
                    current.push(pen);
                }
                VectorCommand::CubicTo {
                    x1,
                    y1,
                    x2,
                    y2,
                    x3,
                    y3,
                } => {
                    let p0 = pen;
                    let p1 = (x1 / div, y1 / div);
                    let p2 = (x2 / div, y2 / div);
                    let p3 = (x3 / div, y3 / div);
                    let steps = 16;
                    for i in 1..=steps {
                        let t = i as f32 / steps as f32;
                        let mt = 1.0 - t;
                        let px = mt * mt * mt * p0.0
                            + 3.0 * mt * mt * t * p1.0
                            + 3.0 * mt * t * t * p2.0
                            + t * t * t * p3.0;
                        let py = mt * mt * mt * p0.1
                            + 3.0 * mt * mt * t * p1.1
                            + 3.0 * mt * t * t * p2.1
                            + t * t * t * p3.1;
                        current.push((px, py));
                    }
                    pen = p3;
                }
                VectorCommand::Close => {
                    if current.len() >= 3 {
                        polygons.push(std::mem::take(&mut current));
                    } else {
                        current.clear();
                    }
                }
            }
        }
        if current.len() >= 3 {
            polygons.push(current);
        }
        polygons
    }
}

/// Parse an ASS `\p` vector drawing command string (e.g. `"m 0 0 l 100 0 100 50 0 50"`).
pub fn parse_vector_drawing(input: &str, scale: u8, baseline_offset: f32) -> VectorDrawing {
    let tokens: Vec<&str> = input.split_whitespace().collect();
    let mut commands = Vec::new();
    let mut mode: Option<char> = None;
    let mut idx = 0;

    while idx < tokens.len() {
        let tok = tokens[idx];
        if tok.len() == 1 {
            let ch = tok.as_bytes()[0] as char;
            if matches!(ch, 'm' | 'n' | 'l' | 'b' | 's' | 'p' | 'c') {
                if ch == 'c' {
                    commands.push(VectorCommand::Close);
                    mode = None;
                } else {
                    mode = Some(ch);
                }
                idx += 1;
                continue;
            }
        }

        match mode {
            Some('m') => {
                if let Some((x, y)) = parse_pair(&tokens, idx) {
                    commands.push(VectorCommand::MoveTo(x, y));
                    idx += 2;
                    mode = Some('l');
                } else {
                    idx += 1;
                }
            }
            Some('n') => {
                if let Some((x, y)) = parse_pair(&tokens, idx) {
                    commands.push(VectorCommand::MoveToNoClose(x, y));
                    idx += 2;
                } else {
                    idx += 1;
                }
            }
            Some('l') => {
                if let Some((x, y)) = parse_pair(&tokens, idx) {
                    commands.push(VectorCommand::LineTo(x, y));
                    idx += 2;
                } else {
                    idx += 1;
                }
            }
            Some('b') => {
                if idx + 5 < tokens.len() {
                    if let (Ok(x1), Ok(y1), Ok(x2), Ok(y2), Ok(x3), Ok(y3)) = (
                        tokens[idx].parse::<f32>(),
                        tokens[idx + 1].parse::<f32>(),
                        tokens[idx + 2].parse::<f32>(),
                        tokens[idx + 3].parse::<f32>(),
                        tokens[idx + 4].parse::<f32>(),
                        tokens[idx + 5].parse::<f32>(),
                    ) {
                        commands.push(VectorCommand::CubicTo {
                            x1,
                            y1,
                            x2,
                            y2,
                            x3,
                            y3,
                        });
                        idx += 6;
                        continue;
                    }
                }
                idx += 1;
            }
            Some('s') | Some('p') => {
                if let Some((x, y)) = parse_pair(&tokens, idx) {
                    commands.push(VectorCommand::BSplineTo(x, y));
                    idx += 2;
                } else {
                    idx += 1;
                }
            }
            _ => idx += 1,
        }
    }

    VectorDrawing {
        scale: scale.max(1),
        baseline_offset,
        commands,
    }
}

fn parse_pair(tokens: &[&str], idx: usize) -> Option<(f32, f32)> {
    let x = tokens.get(idx)?.parse::<f32>().ok()?;
    let y = tokens.get(idx + 1)?.parse::<f32>().ok()?;
    (x.is_finite() && y.is_finite()).then_some((x, y))
}

/// A run of text (or vector drawing) with inline overrides. `None` means "inherit the style".
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TextSpan {
    pub text: String,
    pub colour: Option<Rgba>,
    pub bold: Option<bool>,
    pub italic: Option<bool>,
    pub underline: Option<bool>,
    pub strikeout: Option<bool>,
    pub font_size: Option<f32>,
    pub font_name: Option<String>,
    pub font_weight: Option<u16>,
    pub secondary_colour: Option<Rgba>,
    pub outline_colour: Option<Rgba>,
    pub shadow_colour: Option<Rgba>,
    pub primary_alpha: Option<u8>,
    pub secondary_alpha: Option<u8>,
    pub outline_alpha: Option<u8>,
    pub shadow_alpha: Option<u8>,
    pub border_x: Option<f32>,
    pub border_y: Option<f32>,
    pub shadow_x: Option<f32>,
    pub shadow_y: Option<f32>,
    pub blur: Option<f32>,
    pub edge_blur: Option<f32>,
    pub karaoke: Option<KaraokeTiming>,
    pub drawing: Option<VectorDrawing>,
    pub transforms: Vec<Transform>,
}

/// Resolved per-span styling after evaluating inheritance and `\t(...)` transforms at `t_ms`.
#[derive(Clone, Debug, PartialEq)]
pub struct EvaluatedSpanStyle {
    pub font_name: String,
    pub font_size: f32,
    pub bold: bool,
    pub font_weight: u16,
    pub italic: bool,
    pub underline: bool,
    pub strikeout: bool,
    pub primary_colour: Rgba,
    pub secondary_colour: Rgba,
    pub outline_colour: Rgba,
    pub shadow_colour: Rgba,
    pub border_x: f32,
    pub border_y: f32,
    pub shadow_x: f32,
    pub shadow_y: f32,
    pub blur: f32,
    pub edge_blur: f32,
}

impl TextSpan {
    /// Resolve this span's effective visual properties against `style` at cue-relative `t_ms`.
    pub fn evaluate_style(&self, style: &Style, t_ms: f64, duration_ms: f64) -> EvaluatedSpanStyle {
        let resolve_colour =
            |override_col: Option<Rgba>, override_alpha: Option<u8>, base: Rgba| {
                let mut c = override_col.unwrap_or(base);
                if let Some(a) = override_alpha {
                    c.a = a;
                }
                c
            };

        let bold = self.bold.unwrap_or(style.bold);
        let font_weight = self.font_weight.unwrap_or(if bold { 700 } else { 400 });

        let mut eval = EvaluatedSpanStyle {
            font_name: self
                .font_name
                .clone()
                .unwrap_or_else(|| style.font_name.clone()),
            font_size: self.font_size.unwrap_or(style.font_size),
            bold,
            font_weight,
            italic: self.italic.unwrap_or(style.italic),
            underline: self.underline.unwrap_or(style.underline),
            strikeout: self.strikeout.unwrap_or(style.strikeout),
            primary_colour: resolve_colour(self.colour, self.primary_alpha, style.primary_colour),
            secondary_colour: resolve_colour(
                self.secondary_colour,
                self.secondary_alpha,
                style.secondary_colour,
            ),
            outline_colour: resolve_colour(
                self.outline_colour,
                self.outline_alpha,
                style.outline_colour,
            ),
            shadow_colour: resolve_colour(self.shadow_colour, self.shadow_alpha, style.back_colour),
            border_x: self.border_x.unwrap_or(style.outline),
            border_y: self.border_y.unwrap_or(style.outline),
            shadow_x: self.shadow_x.unwrap_or(style.shadow),
            shadow_y: self.shadow_y.unwrap_or(style.shadow),
            blur: self.blur.unwrap_or(0.0),
            edge_blur: self.edge_blur.unwrap_or(0.0),
        };

        for transform in &self.transforms {
            let p = transform.progress_at(t_ms, duration_ms);
            if p <= 0.0 {
                continue;
            }
            let target = &transform.target;
            if let Some(fs) = target.font_size {
                eval.font_size += (fs - eval.font_size) * p;
            }
            if let Some(c) = target.colour {
                let target_c = Rgba::with_alpha(c.r, c.g, c.b, eval.primary_colour.a);
                eval.primary_colour = eval.primary_colour.lerp(target_c, p);
            }
            if let Some(c) = target.secondary_colour {
                let target_c = Rgba::with_alpha(c.r, c.g, c.b, eval.secondary_colour.a);
                eval.secondary_colour = eval.secondary_colour.lerp(target_c, p);
            }
            if let Some(c) = target.outline_colour {
                let target_c = Rgba::with_alpha(c.r, c.g, c.b, eval.outline_colour.a);
                eval.outline_colour = eval.outline_colour.lerp(target_c, p);
            }
            if let Some(c) = target.shadow_colour {
                let target_c = Rgba::with_alpha(c.r, c.g, c.b, eval.shadow_colour.a);
                eval.shadow_colour = eval.shadow_colour.lerp(target_c, p);
            }
            if let Some(a) = target.primary_alpha {
                eval.primary_colour = eval
                    .primary_colour
                    .lerp(eval.primary_colour.with_alpha_override(a), p);
            }
            if let Some(a) = target.secondary_alpha {
                eval.secondary_colour = eval
                    .secondary_colour
                    .lerp(eval.secondary_colour.with_alpha_override(a), p);
            }
            if let Some(a) = target.outline_alpha {
                eval.outline_colour = eval
                    .outline_colour
                    .lerp(eval.outline_colour.with_alpha_override(a), p);
            }
            if let Some(a) = target.shadow_alpha {
                eval.shadow_colour = eval
                    .shadow_colour
                    .lerp(eval.shadow_colour.with_alpha_override(a), p);
            }
            if let Some(bx) = target.border_x {
                eval.border_x += (bx - eval.border_x) * p;
            }
            if let Some(by) = target.border_y {
                eval.border_y += (by - eval.border_y) * p;
            }
            if let Some(sx) = target.shadow_x {
                eval.shadow_x += (sx - eval.shadow_x) * p;
            }
            if let Some(sy) = target.shadow_y {
                eval.shadow_y += (sy - eval.shadow_y) * p;
            }
            if let Some(blur) = target.blur {
                eval.blur += (blur - eval.blur) * p;
            }
            if let Some(be) = target.edge_blur {
                eval.edge_blur += (be - eval.edge_blur) * p;
            }
        }

        eval
    }
}

/// The result of parsing one ASS event's text.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StyledText {
    pub spans: Vec<TextSpan>,
    pub alignment: Option<Alignment>,
    pub position: Option<(f32, f32)>,
    pub motion: Option<MoveEffect>,
    pub fade: Option<FadeEffect>,
    pub clip: Option<ClipRect>,
    pub transforms: Vec<Transform>,
}

impl StyledText {
    pub fn plain(text: &str) -> Self {
        Self {
            spans: vec![TextSpan {
                text: text.to_string(),
                ..TextSpan::default()
            }],
            ..Self::default()
        }
    }

    /// True if rendering this cue depends on the playback timestamp within the cue
    /// (e.g. `\move`, `\fad`/`\fade`, `\t(...)`, or karaoke tags).
    pub fn has_time_animation(&self) -> bool {
        self.motion.is_some()
            || self.fade.is_some()
            || !self.transforms.is_empty()
            || self
                .spans
                .iter()
                .any(|span| span.karaoke.is_some() || !span.transforms.is_empty())
    }

    /// Evaluate effective script-space `(x, y)` override (`\move` or `\pos`) at `t_ms`.
    pub fn effective_position(&self, t_ms: f64, duration_ms: f64) -> Option<(f32, f32)> {
        if let Some(motion) = self.motion {
            Some(motion.position_at(t_ms, duration_ms))
        } else {
            self.position
        }
    }

    /// Evaluate cue-level fade opacity multiplier in `[0.0, 1.0]` at `t_ms`.
    pub fn fade_opacity(&self, t_ms: f64, duration_ms: f64) -> f32 {
        self.fade
            .map(|fade| fade.opacity_at(t_ms, duration_ms))
            .unwrap_or(1.0)
    }

    /// Evaluate effective rectangular clip after applying cue-level `\t(\clip(...))` transforms.
    pub fn effective_clip(&self, t_ms: f64, duration_ms: f64) -> Option<ClipRect> {
        let mut current = self.clip;
        for transform in &self.transforms {
            if let Some(target_clip) = transform.target.clip {
                let p = transform.progress_at(t_ms, duration_ms);
                if p <= 0.0 {
                    continue;
                }
                current = Some(match current {
                    Some(base) => base.lerp(target_clip, p),
                    None => target_clip,
                });
            }
        }
        current
    }
}

#[derive(Clone, Debug, Default)]
struct Overrides {
    colour: Option<Rgba>,
    secondary_colour: Option<Rgba>,
    outline_colour: Option<Rgba>,
    shadow_colour: Option<Rgba>,
    primary_alpha: Option<u8>,
    secondary_alpha: Option<u8>,
    outline_alpha: Option<u8>,
    shadow_alpha: Option<u8>,
    bold: Option<bool>,
    font_weight: Option<u16>,
    italic: Option<bool>,
    underline: Option<bool>,
    strikeout: Option<bool>,
    font_name: Option<String>,
    font_size: Option<f32>,
    border_x: Option<f32>,
    border_y: Option<f32>,
    shadow_x: Option<f32>,
    shadow_y: Option<f32>,
    blur: Option<f32>,
    edge_blur: Option<f32>,
    drawing_scale: u8,
    drawing_pbo: f32,
    pending_karaoke: Option<KaraokeTiming>,
    karaoke_cursor_ms: f64,
    transforms: Vec<Transform>,
}

impl Overrides {
    fn from_style(style: &Style, karaoke_cursor_ms: f64) -> Self {
        Self {
            colour: Some(style.primary_colour),
            secondary_colour: Some(style.secondary_colour),
            outline_colour: Some(style.outline_colour),
            shadow_colour: Some(style.back_colour),
            primary_alpha: Some(style.primary_colour.a),
            secondary_alpha: Some(style.secondary_colour.a),
            outline_alpha: Some(style.outline_colour.a),
            shadow_alpha: Some(style.back_colour.a),
            bold: Some(style.bold),
            font_weight: Some(if style.bold { 700 } else { 400 }),
            italic: Some(style.italic),
            underline: Some(style.underline),
            strikeout: Some(style.strikeout),
            font_name: (!style.font_name.is_empty()).then(|| style.font_name.clone()),
            font_size: Some(style.font_size),
            border_x: Some(style.outline),
            border_y: Some(style.outline),
            shadow_x: Some(style.shadow),
            shadow_y: Some(style.shadow),
            blur: None,
            edge_blur: None,
            drawing_scale: 0,
            drawing_pbo: 0.0,
            pending_karaoke: None,
            karaoke_cursor_ms,
            transforms: Vec::new(),
        }
    }
}

/// Parse the `Text` field of an ASS/SSA event.
pub fn parse_ass_text(text: &str, style: &Style, styles: &[Style]) -> StyledText {
    let mut result = StyledText::default();
    let mut overrides = Overrides::default();
    let mut buffer = String::new();
    let mut index = 0;

    while index < text.len() {
        let byte = text.as_bytes()[index];
        match byte {
            b'{' => {
                if let Some(close) = text[index + 1..].find('}') {
                    flush_span(&mut result, &mut buffer, &mut overrides);
                    let block = &text[index + 1..index + 1 + close];
                    apply_block(
                        block,
                        &mut overrides,
                        &mut result,
                        &mut buffer,
                        style,
                        styles,
                    );
                    index += close + 2;
                } else {
                    buffer.push('{');
                    index += 1;
                }
            }
            b'\\' => {
                let rest = &text[index + 1..];
                if rest.starts_with('N') || rest.starts_with('n') {
                    buffer.push('\n');
                    index += 2;
                } else if rest.starts_with('h') {
                    buffer.push('\u{a0}');
                    index += 2;
                } else {
                    buffer.push('\\');
                    index += 1;
                }
            }
            _ => match text.get(index..).and_then(|rest| rest.chars().next()) {
                Some(ch) => {
                    buffer.push(ch);
                    index += ch.len_utf8();
                }
                None => break,
            },
        }
    }

    flush_span(&mut result, &mut buffer, &mut overrides);
    result
}

fn flush_span(result: &mut StyledText, buffer: &mut String, overrides: &mut Overrides) {
    if buffer.is_empty() {
        return;
    }
    let content = std::mem::take(buffer);
    let (text, drawing) = if overrides.drawing_scale > 0 {
        let parsed_drawing =
            parse_vector_drawing(&content, overrides.drawing_scale, overrides.drawing_pbo);
        (String::new(), Some(parsed_drawing))
    } else {
        (content, None)
    };
    let karaoke = overrides.pending_karaoke.take();

    result.spans.push(TextSpan {
        text,
        colour: overrides.colour,
        bold: overrides.bold,
        italic: overrides.italic,
        underline: overrides.underline,
        strikeout: overrides.strikeout,
        font_size: overrides.font_size,
        font_name: overrides.font_name.clone(),
        font_weight: overrides.font_weight,
        secondary_colour: overrides.secondary_colour,
        outline_colour: overrides.outline_colour,
        shadow_colour: overrides.shadow_colour,
        primary_alpha: overrides.primary_alpha,
        secondary_alpha: overrides.secondary_alpha,
        outline_alpha: overrides.outline_alpha,
        shadow_alpha: overrides.shadow_alpha,
        border_x: overrides.border_x,
        border_y: overrides.border_y,
        shadow_x: overrides.shadow_x,
        shadow_y: overrides.shadow_y,
        blur: overrides.blur,
        edge_blur: overrides.edge_blur,
        karaoke,
        drawing,
        transforms: overrides.transforms.clone(),
    });
}

/// Split an ASS override block into top-level `\tag...` tokens while keeping
/// nested `\tags` inside parenthesised arguments (such as `\t(0,500,\fs72)`) intact.
fn tokenize_block(block: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let bytes = block.as_bytes();
    let mut depth = 0usize;
    let mut current_start: Option<usize> = None;

    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b'\\' if depth == 0 => {
                if let Some(start) = current_start {
                    let tok = block[start..i].trim();
                    if !tok.is_empty() {
                        tokens.push(tok);
                    }
                }
                current_start = Some(i + 1);
            }
            _ => {}
        }
    }
    if let Some(start) = current_start {
        let tok = block[start..].trim();
        if !tok.is_empty() {
            tokens.push(tok);
        }
    }
    tokens
}

fn apply_block(
    block: &str,
    overrides: &mut Overrides,
    result: &mut StyledText,
    buffer: &mut String,
    base: &Style,
    styles: &[Style],
) {
    for token in tokenize_block(block) {
        let (name, args) = split_command(token);
        match name {
            "N" | "n" => buffer.push('\n'),
            "h" => buffer.push('\u{a0}'),
            "b" => {
                let (bold, weight) = parse_bold(args);
                overrides.bold = Some(bold);
                overrides.font_weight = Some(weight);
            }
            "i" => overrides.italic = Some(parse_switch(args)),
            "u" => overrides.underline = Some(parse_switch(args)),
            "s" => overrides.strikeout = Some(parse_switch(args)),
            "fn" => {
                let font = args.trim();
                overrides.font_name = if font.is_empty() {
                    None
                } else {
                    Some(font.to_string())
                };
            }
            "fs" => {
                if let Some(size) = parse_finite_f32(args) {
                    if size > 0.0 {
                        overrides.font_size = Some(size);
                    }
                }
            }
            "an" => {
                if let Some(alignment) = args.trim().parse::<u8>().ok().and_then(Alignment::new) {
                    result.alignment = Some(alignment);
                }
            }
            "a" => {
                if let Some(alignment) = args
                    .trim()
                    .parse::<u8>()
                    .ok()
                    .and_then(Alignment::from_ssa_legacy)
                {
                    result.alignment = Some(alignment);
                }
            }
            "pos" => {
                let nums = parse_paren_numbers(args);
                if nums.len() >= 2 {
                    result.position = Some((nums[0], nums[1]));
                    result.motion = None;
                }
            }
            "move" => {
                let nums = parse_paren_numbers(args);
                if nums.len() >= 4 {
                    let (t1_ms, t2_ms) = if nums.len() >= 6 {
                        (Some(nums[4] as f64), Some(nums[5] as f64))
                    } else {
                        (None, None)
                    };
                    result.motion = Some(MoveEffect {
                        x1: nums[0],
                        y1: nums[1],
                        x2: nums[2],
                        y2: nums[3],
                        t1_ms,
                        t2_ms,
                    });
                    result.position = Some((nums[0], nums[1]));
                }
            }
            "c" | "1c" => {
                if let Some((colour, has_alpha)) = Rgba::from_ass_with_alpha_flag(args) {
                    overrides.colour = Some(colour);
                    if has_alpha {
                        overrides.primary_alpha = Some(colour.a);
                    }
                }
            }
            "2c" => {
                if let Some((colour, has_alpha)) = Rgba::from_ass_with_alpha_flag(args) {
                    overrides.secondary_colour = Some(colour);
                    if has_alpha {
                        overrides.secondary_alpha = Some(colour.a);
                    }
                }
            }
            "3c" => {
                if let Some((colour, has_alpha)) = Rgba::from_ass_with_alpha_flag(args) {
                    overrides.outline_colour = Some(colour);
                    if has_alpha {
                        overrides.outline_alpha = Some(colour.a);
                    }
                }
            }
            "4c" => {
                if let Some((colour, has_alpha)) = Rgba::from_ass_with_alpha_flag(args) {
                    overrides.shadow_colour = Some(colour);
                    if has_alpha {
                        overrides.shadow_alpha = Some(colour.a);
                    }
                }
            }
            "alpha" => {
                if let Some(a) = Rgba::from_ass_alpha(args) {
                    overrides.primary_alpha = Some(a);
                    overrides.secondary_alpha = Some(a);
                    overrides.outline_alpha = Some(a);
                    overrides.shadow_alpha = Some(a);
                }
            }
            "1a" => {
                if let Some(a) = Rgba::from_ass_alpha(args) {
                    overrides.primary_alpha = Some(a);
                }
            }
            "2a" => {
                if let Some(a) = Rgba::from_ass_alpha(args) {
                    overrides.secondary_alpha = Some(a);
                }
            }
            "3a" => {
                if let Some(a) = Rgba::from_ass_alpha(args) {
                    overrides.outline_alpha = Some(a);
                }
            }
            "4a" => {
                if let Some(a) = Rgba::from_ass_alpha(args) {
                    overrides.shadow_alpha = Some(a);
                }
            }
            "bord" => {
                if let Some(v) = parse_finite_f32(args) {
                    let v = v.max(0.0);
                    overrides.border_x = Some(v);
                    overrides.border_y = Some(v);
                }
            }
            "xbord" => {
                if let Some(v) = parse_finite_f32(args) {
                    overrides.border_x = Some(v.max(0.0));
                }
            }
            "ybord" => {
                if let Some(v) = parse_finite_f32(args) {
                    overrides.border_y = Some(v.max(0.0));
                }
            }
            "shad" => {
                if let Some(v) = parse_finite_f32(args) {
                    let v = v.max(0.0);
                    overrides.shadow_x = Some(v);
                    overrides.shadow_y = Some(v);
                }
            }
            "xshad" => {
                if let Some(v) = parse_finite_f32(args) {
                    overrides.shadow_x = Some(v);
                }
            }
            "yshad" => {
                if let Some(v) = parse_finite_f32(args) {
                    overrides.shadow_y = Some(v);
                }
            }
            "blur" => {
                if let Some(v) = parse_finite_f32(args) {
                    overrides.blur = Some(v.max(0.0));
                }
            }
            "be" => {
                if let Some(v) = parse_finite_f32(args) {
                    overrides.edge_blur = Some(v.max(0.0));
                }
            }
            "fad" => {
                let nums = parse_paren_numbers(args);
                if nums.len() >= 2 {
                    result.fade = Some(FadeEffect::Simple {
                        fade_in_ms: nums[0].max(0.0) as f64,
                        fade_out_ms: nums[1].max(0.0) as f64,
                    });
                }
            }
            "fade" => {
                let nums = parse_paren_numbers(args);
                if nums.len() >= 7 {
                    result.fade = Some(FadeEffect::Complex {
                        a1: nums[0].round().clamp(0.0, 255.0) as u8,
                        a2: nums[1].round().clamp(0.0, 255.0) as u8,
                        a3: nums[2].round().clamp(0.0, 255.0) as u8,
                        t1_ms: nums[3].max(0.0) as f64,
                        t2_ms: nums[4].max(0.0) as f64,
                        t3_ms: nums[5].max(0.0) as f64,
                        t4_ms: nums[6].max(0.0) as f64,
                    });
                }
            }
            "clip" | "iclip" => {
                let nums = parse_paren_numbers(args);
                if nums.len() == 4 {
                    result.clip = Some(ClipRect {
                        x1: nums[0],
                        y1: nums[1],
                        x2: nums[2],
                        y2: nums[3],
                        inverse: name == "iclip",
                    });
                }
            }
            "k" | "kf" | "K" | "ko" => {
                if let Some(cs) = parse_finite_f32(args) {
                    let duration_ms = (cs.max(0.0) as f64) * 10.0;
                    let mode = match name {
                        "kf" | "K" => KaraokeMode::Sweep,
                        "ko" => KaraokeMode::Outline,
                        _ => KaraokeMode::Fill,
                    };
                    let start_ms = overrides.karaoke_cursor_ms;
                    overrides.karaoke_cursor_ms += duration_ms;
                    overrides.pending_karaoke = Some(KaraokeTiming {
                        mode,
                        start_ms,
                        duration_ms,
                    });
                }
            }
            "t" => {
                if let Some(transform) = parse_transform(args) {
                    if transform.target.clip.is_some() {
                        result.transforms.push(transform.clone());
                    }
                    overrides.transforms.push(transform);
                }
            }
            "p" => {
                if let Some(scale) = parse_finite_f32(args) {
                    overrides.drawing_scale = scale.round().clamp(0.0, 16.0) as u8;
                }
            }
            "pbo" => {
                if let Some(offset) = parse_finite_f32(args) {
                    overrides.drawing_pbo = offset;
                }
            }
            "r" => {
                let name = args.trim();
                let cursor = overrides.karaoke_cursor_ms;
                *overrides = if name.is_empty() {
                    Overrides {
                        karaoke_cursor_ms: cursor,
                        ..Overrides::default()
                    }
                } else {
                    styles
                        .iter()
                        .find(|style| style.name.eq_ignore_ascii_case(name))
                        .map(|s| Overrides::from_style(s, cursor))
                        .unwrap_or_else(|| Overrides::from_style(base, cursor))
                };
            }
            _ => {}
        }
    }
}

/// Split an override token (without leading `\`) into `(command_name, argument)`.
fn split_command(token: &str) -> (&str, &str) {
    // Explicit priority prefixes for commands that start with digits, share prefixes,
    // or take arbitrary alphabetic arguments (`\fn`, `\r`).
    const EXACT_PREFIXES: &[&str] = &[
        "1c", "2c", "3c", "4c", "1a", "2a", "3a", "4a", "alpha", "xbord", "ybord", "bord", "xshad",
        "yshad", "shad", "blur", "fade", "fad", "move", "iclip", "clip", "pos", "pbo", "fn", "fs",
        "an", "be", "kf", "ko",
    ];
    for &prefix in EXACT_PREFIXES {
        if let Some(rest) = token.strip_prefix(prefix) {
            return (prefix, rest);
        }
    }
    if let Some(rest) = token.strip_prefix('r') {
        return ("r", rest);
    }
    if let Some(rest) = token.strip_prefix('t') {
        if rest.trim_start().starts_with('(') {
            return ("t", rest);
        }
    }
    if let Some(rest) = token.strip_prefix('K') {
        if rest
            .trim_start()
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit() || c == '+' || c == '-')
        {
            return ("K", rest);
        }
    }
    if let Some(rest) = token.strip_prefix('k') {
        if rest
            .trim_start()
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit() || c == '+' || c == '-')
        {
            return ("k", rest);
        }
    }
    if let Some(rest) = token.strip_prefix('p') {
        if rest
            .trim_start()
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit())
        {
            return ("p", rest);
        }
    }
    if let Some(rest) = token.strip_prefix('a') {
        if rest
            .trim_start()
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit())
        {
            return ("a", rest);
        }
    }

    let end = token
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(token.len());
    (&token[..end], &token[end..])
}

fn parse_transform(args: &str) -> Option<Transform> {
    let trimmed = args.trim();
    let inner = trimmed.strip_prefix('(')?.strip_suffix(')')?;
    let parts = split_top_level_commas(inner);
    if parts.is_empty() {
        return None;
    }

    let (start_ms, end_ms, accel, tag_block) = match parts.len() {
        1 => (None, None, 1.0, parts[0]),
        2 => {
            if parts[1].contains('\\') {
                let accel = parse_finite_f32(parts[0]).unwrap_or(1.0);
                (None, None, accel, parts[1])
            } else {
                // Malformed `\t(0,100)` with no tag block: ignore cleanly.
                return None;
            }
        }
        3 => {
            let t1 = parse_finite_f32(parts[0])? as f64;
            let t2 = parse_finite_f32(parts[1])? as f64;
            (Some(t1), Some(t2), 1.0, parts[2])
        }
        _ => {
            let t1 = parse_finite_f32(parts[0])? as f64;
            let t2 = parse_finite_f32(parts[1])? as f64;
            let accel = parse_finite_f32(parts[2]).unwrap_or(1.0);
            (Some(t1), Some(t2), accel, parts[3])
        }
    };

    if !tag_block.contains('\\') {
        return None;
    }

    let mut target = TransformTarget::default();
    let mut any = false;
    for token in tokenize_block(tag_block) {
        let (name, tag_args) = split_command(token);
        match name {
            "fs" => {
                if let Some(size) = parse_finite_f32(tag_args) {
                    if size > 0.0 {
                        target.font_size = Some(size);
                        any = true;
                    }
                }
            }
            "c" | "1c" => {
                if let Some((col, has_alpha)) = Rgba::from_ass_with_alpha_flag(tag_args) {
                    target.colour = Some(col);
                    if has_alpha {
                        target.primary_alpha = Some(col.a);
                    }
                    any = true;
                }
            }
            "2c" => {
                if let Some((col, has_alpha)) = Rgba::from_ass_with_alpha_flag(tag_args) {
                    target.secondary_colour = Some(col);
                    if has_alpha {
                        target.secondary_alpha = Some(col.a);
                    }
                    any = true;
                }
            }
            "3c" => {
                if let Some((col, has_alpha)) = Rgba::from_ass_with_alpha_flag(tag_args) {
                    target.outline_colour = Some(col);
                    if has_alpha {
                        target.outline_alpha = Some(col.a);
                    }
                    any = true;
                }
            }
            "4c" => {
                if let Some((col, has_alpha)) = Rgba::from_ass_with_alpha_flag(tag_args) {
                    target.shadow_colour = Some(col);
                    if has_alpha {
                        target.shadow_alpha = Some(col.a);
                    }
                    any = true;
                }
            }
            "alpha" => {
                if let Some(a) = Rgba::from_ass_alpha(tag_args) {
                    target.primary_alpha = Some(a);
                    target.secondary_alpha = Some(a);
                    target.outline_alpha = Some(a);
                    target.shadow_alpha = Some(a);
                    any = true;
                }
            }
            "1a" => {
                if let Some(a) = Rgba::from_ass_alpha(tag_args) {
                    target.primary_alpha = Some(a);
                    any = true;
                }
            }
            "2a" => {
                if let Some(a) = Rgba::from_ass_alpha(tag_args) {
                    target.secondary_alpha = Some(a);
                    any = true;
                }
            }
            "3a" => {
                if let Some(a) = Rgba::from_ass_alpha(tag_args) {
                    target.outline_alpha = Some(a);
                    any = true;
                }
            }
            "4a" => {
                if let Some(a) = Rgba::from_ass_alpha(tag_args) {
                    target.shadow_alpha = Some(a);
                    any = true;
                }
            }
            "bord" => {
                if let Some(v) = parse_finite_f32(tag_args) {
                    let v = v.max(0.0);
                    target.border_x = Some(v);
                    target.border_y = Some(v);
                    any = true;
                }
            }
            "xbord" => {
                if let Some(v) = parse_finite_f32(tag_args) {
                    target.border_x = Some(v.max(0.0));
                    any = true;
                }
            }
            "ybord" => {
                if let Some(v) = parse_finite_f32(tag_args) {
                    target.border_y = Some(v.max(0.0));
                    any = true;
                }
            }
            "shad" => {
                if let Some(v) = parse_finite_f32(tag_args) {
                    let v = v.max(0.0);
                    target.shadow_x = Some(v);
                    target.shadow_y = Some(v);
                    any = true;
                }
            }
            "xshad" => {
                if let Some(v) = parse_finite_f32(tag_args) {
                    target.shadow_x = Some(v);
                    any = true;
                }
            }
            "yshad" => {
                if let Some(v) = parse_finite_f32(tag_args) {
                    target.shadow_y = Some(v);
                    any = true;
                }
            }
            "blur" => {
                if let Some(v) = parse_finite_f32(tag_args) {
                    target.blur = Some(v.max(0.0));
                    any = true;
                }
            }
            "be" => {
                if let Some(v) = parse_finite_f32(tag_args) {
                    target.edge_blur = Some(v.max(0.0));
                    any = true;
                }
            }
            "clip" | "iclip" => {
                let nums = parse_paren_numbers(tag_args);
                if nums.len() == 4 {
                    target.clip = Some(ClipRect {
                        x1: nums[0],
                        y1: nums[1],
                        x2: nums[2],
                        y2: nums[3],
                        inverse: name == "iclip",
                    });
                    any = true;
                }
            }
            _ => {}
        }
    }

    any.then_some(Transform {
        start_ms,
        end_ms,
        accel,
        target,
    })
}

fn split_top_level_commas(input: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, &b) in input.as_bytes().iter().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                parts.push(input[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(input[start..].trim());
    parts
}

fn parse_paren_numbers(args: &str) -> Vec<f32> {
    let args = args.trim();
    let inner = args
        .strip_prefix('(')
        .and_then(|rest| rest.strip_suffix(')'))
        .unwrap_or(args);
    inner.split(',').filter_map(parse_finite_f32).collect()
}

fn parse_finite_f32(value: &str) -> Option<f32> {
    let parsed = value.trim().parse::<f32>().ok()?;
    parsed.is_finite().then_some(parsed)
}

fn parse_switch(args: &str) -> bool {
    let args = args.trim();
    if args.is_empty() {
        return true;
    }
    args.parse::<f32>().map(|value| value > 0.0).unwrap_or(true)
}

fn parse_bold(args: &str) -> (bool, u16) {
    let args = args.trim();
    if args.is_empty() {
        return (true, 700);
    }
    match args.parse::<i32>() {
        Ok(0) => (false, 400),
        Ok(1) => (true, 700),
        Ok(w) if w >= 100 => {
            let clamped = w.clamp(100, 900) as u16;
            (clamped >= 600, clamped)
        }
        Ok(v) if v < 0 => (true, 700),
        _ => (true, 700),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Style;

    fn style() -> Style {
        Style::srt_default()
    }

    #[test]
    fn parses_bold_italic_colour_size_alignment_and_position() {
        let text = "{\\b1}Bold{\\b0} {\\i1}Italic{\\i0} {\\c&H0000FF&}Red{\\c&HFFFFFF&} {\\fs72}Big{\\an8}{\\pos(960,100)}";
        let parsed = parse_ass_text(text, &style(), &[style()]);
        assert_eq!(parsed.alignment, Alignment::new(8));
        assert_eq!(parsed.position, Some((960.0, 100.0)));

        let bold = parsed.spans.iter().find(|s| s.text == "Bold").unwrap();
        assert_eq!(bold.bold, Some(true));
        let italic = parsed.spans.iter().find(|s| s.text == "Italic").unwrap();
        assert_eq!(italic.italic, Some(true));
        let red = parsed.spans.iter().find(|s| s.text == "Red").unwrap();
        assert_eq!(red.colour, Some(Rgba::rgb(255, 0, 0)));
        let big = parsed.spans.iter().find(|s| s.text == "Big").unwrap();
        assert_eq!(big.font_size, Some(72.0));
    }

    #[test]
    fn parses_move_fade_clip_colors_alpha_border_shadow_blur_and_font() {
        let text = concat!(
            r"{\fnSegoe UI\b700\2c&H00FF00&\3c&HFF0000&\4c&H102030&}",
            r"{\alpha&H40&\1a&H00&\3a&H80&\4a&HC0&}",
            r"{\bord3.5\shad2.5\blur4\be1}",
            r"{\move(100,200,500,600,100,500)\fad(200,300)\clip(10,20,300,400)}",
            "Styled"
        );
        let parsed = parse_ass_text(text, &style(), &[style()]);
        assert_eq!(
            parsed.effective_position(100.0, 1000.0),
            Some((100.0, 200.0))
        );
        assert_eq!(
            parsed.effective_position(300.0, 1000.0),
            Some((300.0, 400.0))
        );
        assert_eq!(
            parsed.effective_position(500.0, 1000.0),
            Some((500.0, 600.0))
        );

        assert!((parsed.fade_opacity(0.0, 1000.0) - 0.0).abs() < 1e-4);
        assert!((parsed.fade_opacity(100.0, 1000.0) - 0.5).abs() < 1e-4);
        assert!((parsed.fade_opacity(500.0, 1000.0) - 1.0).abs() < 1e-4);
        assert!((parsed.fade_opacity(850.0, 1000.0) - 0.5).abs() < 1e-4);

        let clip = parsed.clip.unwrap();
        assert!(!clip.inverse);
        assert_eq!(
            (clip.x1, clip.y1, clip.x2, clip.y2),
            (10.0, 20.0, 300.0, 400.0)
        );

        let span = &parsed.spans[0];
        assert_eq!(span.font_name.as_deref(), Some("Segoe UI"));
        assert_eq!(span.font_weight, Some(700));
        assert_eq!(span.secondary_colour, Some(Rgba::rgb(0, 255, 0)));
        assert_eq!(span.outline_colour, Some(Rgba::rgb(0, 0, 255)));
        assert_eq!(span.shadow_colour, Some(Rgba::rgb(0x30, 0x20, 0x10)));
        assert_eq!(span.primary_alpha, Some(255));
        assert_eq!(span.outline_alpha, Some(127));
        assert_eq!(span.shadow_alpha, Some(63));
        assert_eq!(span.border_x, Some(3.5));
        assert_eq!(span.shadow_x, Some(2.5));
        assert_eq!(span.blur, Some(4.0));
        assert_eq!(span.edge_blur, Some(1.0));
    }

    #[test]
    fn parses_complex_fade_and_time_transforms() {
        let text = r"{\fade(255,0,255,0,200,800,1000)\fs40\c&HFFFFFF&\clip(0,0,100,100)\t(0,1000,\fs80\c&H0000FF&\bord6\clip(0,0,500,500))}Grow";
        let parsed = parse_ass_text(text, &style(), &[]);
        assert!(parsed.has_time_animation());
        assert!((parsed.fade_opacity(0.0, 1000.0) - 0.0).abs() < 1e-4);
        assert!((parsed.fade_opacity(100.0, 1000.0) - 0.5).abs() < 1e-2);
        assert!((parsed.fade_opacity(500.0, 1000.0) - 1.0).abs() < 1e-4);
        assert!((parsed.fade_opacity(900.0, 1000.0) - 0.5).abs() < 1e-2);

        let mid_style = parsed.spans[0].evaluate_style(&style(), 500.0, 1000.0);
        assert!((mid_style.font_size - 60.0).abs() < 0.1);
        assert_eq!(mid_style.primary_colour.r, 255);
        assert!(mid_style.primary_colour.g < 140 && mid_style.primary_colour.g > 115);

        let mid_clip = parsed.effective_clip(500.0, 1000.0).unwrap();
        assert!((mid_clip.x2 - 300.0).abs() < 0.1);
    }

    #[test]
    fn parses_karaoke_and_vector_drawings() {
        let karaoke = parse_ass_text(r"{\k50}Hel{\kf100}lo{\ko25}!", &style(), &[]);
        assert_eq!(karaoke.spans.len(), 3);
        let k0 = karaoke.spans[0].karaoke.unwrap();
        let k1 = karaoke.spans[1].karaoke.unwrap();
        let k2 = karaoke.spans[2].karaoke.unwrap();
        assert_eq!(k0.mode, KaraokeMode::Fill);
        assert_eq!((k0.start_ms, k0.duration_ms), (0.0, 500.0));
        assert_eq!(k1.mode, KaraokeMode::Sweep);
        assert_eq!((k1.start_ms, k1.duration_ms), (500.0, 1000.0));
        assert!((k1.progress_at(1000.0) - 0.5).abs() < 1e-4);
        assert_eq!(k2.mode, KaraokeMode::Outline);
        assert_eq!((k2.start_ms, k2.duration_ms), (1500.0, 250.0));

        let drawing = parse_ass_text(r"{\p1}m 0 0 l 100 0 100 50 0 50{\p0}", &style(), &[]);
        let vec_draw = drawing.spans[0].drawing.as_ref().unwrap();
        assert_eq!(vec_draw.bounds(), Some((0.0, 0.0, 100.0, 50.0)));
        assert_eq!(vec_draw.flatten_polygons().len(), 1);
    }

    #[test]
    fn line_breaks_and_unknown_tags() {
        let parsed = parse_ass_text("one\\Ntwo\\nthree {\\blur3\\t(0,100)}four", &style(), &[]);
        let joined: String = parsed.spans.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(joined, "one\ntwo\nthree four");
        assert_eq!(parsed.spans.len(), 2);
        assert_eq!(parsed.spans[1].blur, Some(3.0));
    }

    #[test]
    fn reset_returns_to_base_or_named_style() {
        let base = style();
        let mut other = style();
        other.name = "Other".into();
        other.primary_colour = Rgba::rgb(0, 255, 0);
        other.bold = true;
        other.font_size = 90.0;

        let parsed = parse_ass_text(
            "{\\b1\\c&H0000FF&}x{\\r}y{\\rOther}z",
            &base,
            &[base.clone(), other],
        );
        let x = &parsed.spans[0];
        assert_eq!(x.colour, Some(Rgba::rgb(255, 0, 0)));
        assert_eq!(x.bold, Some(true));
        let y = &parsed.spans[1];
        assert_eq!(y.colour, None);
        assert_eq!(y.bold, None);
        let z = &parsed.spans[2];
        assert_eq!(z.colour, Some(Rgba::rgb(0, 255, 0)));
        assert_eq!(z.bold, Some(true));
        assert_eq!(z.font_size, Some(90.0));
    }

    #[test]
    fn multibyte_text_around_tag_boundaries_is_preserved() {
        for (text, expected) in [
            ("é{\\b1}ü", "éü"),
            ("日本{\\i1}語", "日本語"),
            ("😀{\\c&H00FFFF&}🎬", "😀🎬"),
            ("é{ü", "é{ü"),
        ] {
            let parsed = parse_ass_text(text, &style(), &[]);
            let joined: String = parsed.spans.iter().map(|span| span.text.as_str()).collect();
            assert_eq!(joined, expected, "input: {text}");
        }
    }

    #[test]
    fn malformed_blocks_do_not_panic_or_drop_text() {
        for text in [
            "{\\b1 unclosed",
            "{}text",
            "{\\\\}{\\",
            "a\\Nb\\\\c",
            "{\\pos(}x",
            "{\\fs}x",
            "{\\t(0,100,\\clip(1,2)}x",
            "{\\move(1,2)}x",
            "{\\p1}m bad coords{\\p0}ok",
        ] {
            let parsed = parse_ass_text(text, &style(), &[]);
            assert!(!parsed.spans.is_empty());
        }
    }

    #[test]
    fn malformed_tags_never_panic_or_grow_text() {
        std::env::set_var("NOVA_MUTE", "1");
        let base = style();
        let mut named = style();
        named.name = "Other".into();
        for &seed in harness::SEEDS {
            for &len in harness::LENGTHS {
                let input = harness::text(seed, len);
                let parsed = parse_ass_text(&input, &base, &[base.clone(), named.clone()]);
                let emitted: usize = parsed.spans.iter().map(|span| span.text.len()).sum();
                // Tags are consumed, never duplicated; \N/\h fit in their source bytes.
                assert!(emitted <= input.len());
            }
        }
    }
}

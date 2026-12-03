//! GPUI shell for the dependency-free ASS renderer.
//!
//! The host supplies a parsed document and the video rectangle/time each frame;
//! this view only plans active events and paints their text above the video.
//! It is deliberately presentation-only: no input handlers, no focus, and no
//! subprocesses, so keystrokes and mouse events still reach the player.

use std::io::Read;
use std::path::Path;

use gpui::prelude::*;
use gpui::{div, px, rgba, Context, IntoElement, Render, Window};

use crate::ass::AssDocument;
use crate::ass_layout::{self, RenderPlan, RenderTarget, SystemTextShaping};

const MAX_ASS_BYTES: usize = 8 * 1024 * 1024;

/// Video rectangle and playback time for one overlay frame. Coordinates and
/// sizes are GPUI logical pixels relative to the player window.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AssFrame {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub time: f64,
}

impl AssFrame {
    pub fn valid(self) -> bool {
        self.width > 0.0
            && self.height > 0.0
            && self.width.is_finite()
            && self.height.is_finite()
            && self.x.is_finite()
            && self.y.is_finite()
            && self.time.is_finite()
    }
}

/// Place the overlay over the aspect-fitted video rectangle. `top` is the
/// menu-bar height; the host already subtracted the HUD reserve from the
/// available area.
pub fn frame_for_video(video: (f32, f32, f32, f32), top: f32, time: f64) -> AssFrame {
    let (x, y, width, height) = video;
    AssFrame {
        x,
        y: y + top,
        width,
        height,
        time,
    }
}

/// Load a sidecar ASS/SSA document. Non-ASS files and read/parse failures are
/// ignored: native remains responsible for embedded and externally selected
/// subtitle tracks that this lightweight renderer cannot represent.
pub fn document_for_media(media: &Path) -> Option<AssDocument> {
    ["ass", "ssa"]
        .iter()
        .find_map(|extension| document_from_path(&media.with_extension(extension)))
}

/// Parse one explicit `.ass`/`.ssa` path (used for externally chosen tracks).
pub fn document_from_path(path: &Path) -> Option<AssDocument> {
    let ass = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("ass") || ext.eq_ignore_ascii_case("ssa"));
    if !ass || !path.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    let read = std::fs::File::open(path)
        .ok()?
        .take(MAX_ASS_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if read > MAX_ASS_BYTES {
        return None;
    }
    Some(crate::ass::parse(&String::from_utf8_lossy(&bytes)))
}

fn color(primary: crate::ass::AssColor) -> u32 {
    ((primary.r as u32) << 24)
        | ((primary.g as u32) << 16)
        | ((primary.b as u32) << 8)
        | primary.a as u32
}

/// One ASS document or a precomputed plan, plus the last frame the host fed in.
pub struct AssOverlay {
    document: Option<AssDocument>,
    plan: Option<RenderPlan>,
    frame: AssFrame,
    shaper: SystemTextShaping,
}

impl Default for AssOverlay {
    fn default() -> Self {
        Self::new()
    }
}

impl AssOverlay {
    pub fn new() -> Self {
        Self {
            document: None,
            plan: None,
            frame: AssFrame::default(),
            shaper: SystemTextShaping::new(),
        }
    }

    /// Replace the document. `None` clears the overlay.
    pub fn set_document(&mut self, document: Option<AssDocument>, cx: &mut Context<Self>) {
        self.document = document;
        self.plan = None;
        cx.notify();
    }

    /// Paint a plan produced by `AssService` (native subtitle bridge). No
    /// notify: the playback host already renders this view every frame.
    pub fn set_plan(&mut self, plan: Option<RenderPlan>, frame: AssFrame, _cx: &mut Context<Self>) {
        self.plan = plan;
        self.frame = frame;
    }

    /// Feed the current video rect/time. Called every frame; no notify, since
    /// the host is already rendering this view as a child.
    pub fn set_frame(&mut self, frame: AssFrame, _cx: &mut Context<Self>) {
        self.frame = frame;
    }

    pub fn has_document(&self) -> bool {
        self.document.as_ref().is_some_and(|doc| !doc.is_empty())
    }
}

impl Render for AssOverlay {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let frame = self.frame;
        if !frame.valid() {
            return div().into_any_element();
        }
        let computed;
        let plan = if let Some(plan) = &self.plan {
            plan
        } else if let Some(document) = &self.document {
            computed = ass_layout::render_plan(
                document,
                frame.time,
                RenderTarget {
                    width: frame.width as f64,
                    height: frame.height as f64,
                },
                &self.shaper,
            );
            &computed
        } else {
            return div().into_any_element();
        };
        let mut layer = div()
            .absolute()
            .left(px(frame.x))
            .top(px(frame.y))
            .w(px(frame.width))
            .h(px(frame.height));
        for event in &plan.events {
            for run in &event.runs {
                let size = (run.font_size as f32).clamp(1.0, 512.0);
                let mut text = div()
                    .absolute()
                    .left(px(run.origin.x as f32))
                    .top(px((run.origin.y - run.ascent) as f32))
                    .font_family(run.font.family.clone())
                    .text_size(px(size))
                    .text_color(rgba(color(run.color)))
                    .child(run.text.clone());
                if run.font.weight >= 600 {
                    text = text.font_weight(gpui::FontWeight::BOLD);
                }
                layer = layer.child(text);
            }
        }
        layer.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_follows_the_video_rect_and_menu_offset() {
        let frame = frame_for_video((133.25, 20.0, 533.5, 300.0), 38.0, 12.5);
        assert_eq!(
            frame,
            AssFrame {
                x: 133.25,
                y: 58.0,
                width: 533.5,
                height: 300.0,
                time: 12.5,
            }
        );
        assert!(frame.valid());
        assert!(!AssFrame {
            width: 0.0,
            ..frame
        }
        .valid());
        assert!(!AssFrame {
            time: f64::NAN,
            ..frame
        }
        .valid());
    }

    #[test]
    fn ass_colors_keep_rgba_byte_order() {
        assert_eq!(
            color(crate::ass::AssColor {
                r: 1,
                g: 2,
                b: 3,
                a: 4
            }),
            0x01020304
        );
        assert_eq!(
            color(crate::ass::AssColor {
                r: 255,
                g: 255,
                b: 255,
                a: 255
            }),
            0xffff_ffff
        );
    }

    #[test]
    fn only_ass_sidecars_parse_into_documents() {
        let dir = std::env::temp_dir().join(format!("nova-ass-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let media = dir.join("movie.mp4");
        let sidecar = media.with_extension("ass");
        std::fs::write(
            &sidecar,
            "[Script Info]\nPlayResX: 1920\nPlayResY: 1080\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Hello\n",
        )
        .unwrap();
        let document = document_for_media(&media).unwrap();
        assert_eq!(document.events.len(), 1);
        assert_eq!(document.events[0].runs[0].text, "Hello");
        assert_eq!(document.active(1.5).count(), 1);
        assert_eq!(document.active(3.0).count(), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

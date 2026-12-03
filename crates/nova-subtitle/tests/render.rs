use nova_subtitle::{parse_auto, RenderOptions, Renderer};
use std::sync::{Mutex, OnceLock};

const SRT_FIXTURE: &str = include_str!("../fixtures/basic.srt");
const ASS_FIXTURE: &str = include_str!("../fixtures/advanced.ass");

fn renderer() -> std::sync::MutexGuard<'static, Renderer> {
    static RENDERER: OnceLock<Mutex<Renderer>> = OnceLock::new();
    RENDERER
        .get_or_init(|| Mutex::new(Renderer::new()))
        .lock()
        .expect("renderer mutex poisoned")
}

#[test]
fn srt_bitmap_has_text_inside_canvas() {
    let track = parse_auto(SRT_FIXTURE).unwrap();
    let bitmap = renderer()
        .render_track_at(&track, 1.5, 960, 540, &RenderOptions::default())
        .unwrap();

    assert_eq!(bitmap.width, 960);
    assert_eq!(bitmap.height, 540);
    assert_eq!(bitmap.pixels.len(), 960 * 540 * 4);

    let painted = bitmap.non_transparent_pixels();
    assert!(painted > 200, "expected glyph pixels, got {painted}");

    let (x, y, width, height) = bitmap.content_bounds().expect("visible text");
    assert!(width > 20 && height > 10);
    assert!(x > 0, "text starts at the left edge: {x}");
    assert!(x + width < 960, "text touches the right edge");
    assert!(y > 300, "subtitle should sit in the lower half, y={y}");
    assert!(y + height <= 540);
}

#[test]
fn ass_position_colour_and_alpha_render() {
    let track = parse_auto(ASS_FIXTURE).unwrap();
    let event = track
        .events()
        .iter()
        .find(|event| event.text.contains("Centered"))
        .unwrap();
    let bitmap = renderer()
        .render_event(&track, event, 960, 540, &RenderOptions::default())
        .unwrap();

    let (x, y, width, height) = bitmap.content_bounds().expect("visible text");
    let centre_x = x + width / 2;
    let centre_y = y + height / 2;
    assert!(
        centre_x.abs_diff(480) < 100,
        "\\pos/\\an5 should centre horizontally, centre_x={centre_x}"
    );
    assert!(
        centre_y.abs_diff(270) < 100,
        "\\pos/\\an5 should centre vertically, centre_y={centre_y}"
    );

    let mut yellow = 0;
    let mut translucent = 0;
    for index in (0..bitmap.rgba().len()).step_by(4) {
        let pixel = &bitmap.rgba()[index..index + 4];
        if pixel[3] > 0 && pixel[3] < 255 {
            translucent += 1;
        }
        if pixel[0] > 150 && pixel[1] > 150 && pixel[2] < 100 {
            yellow += 1;
        }
    }
    assert!(yellow > 100, "expected yellow glyph pixels, got {yellow}");
    assert!(
        translucent > 0,
        "semi-transparent ASS shadow should survive compositing"
    );
}

#[test]
fn tiny_canvas_clips_without_panicking() {
    let track = parse_auto(ASS_FIXTURE).unwrap();
    let bitmap = renderer()
        .render_track_at(&track, 3.0, 32, 18, &RenderOptions::default())
        .unwrap();
    assert_eq!(bitmap.pixels.len(), 32 * 18 * 4);
}

#[test]
fn oversized_canvas_returns_none_instead_of_panicking() {
    let track = parse_auto(SRT_FIXTURE).unwrap();
    let bitmap =
        renderer().render_track_at(&track, 1.5, u32::MAX, u32::MAX, &RenderOptions::default());
    assert!(bitmap.is_none());
}

#[test]
fn malformed_input_renders_without_panicking() {
    let documents = [
        "1\n00:00:01,000 --> 00:00:02,000\n{\\b1}not really an ASS tag",
        "1\n00:00:01,000 --> 00:00:02,000\n\\N\\\\N{}{}",
        "[Script Info]\nScriptType: v4.00+\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Missing,,0,0,0,,{\\pos(-500,-500)\\fs9999}x",
    ];
    let mut renderer = renderer();
    for document in documents {
        if let Ok(track) = parse_auto(document) {
            let bitmap = renderer
                .render_track_at(&track, 1.5, 320, 180, &RenderOptions::default())
                .unwrap();
            assert_eq!(bitmap.pixels.len(), 320 * 180 * 4);
        }
    }
}

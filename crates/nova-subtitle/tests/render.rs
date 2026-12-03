use nova_subtitle::{parse_auto, RenderOptions, Renderer};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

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

fn decoration_document(underline: u8, strikeout: u8, outline: u8, shadow: u8) -> String {
    format!(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 960\nPlayResY: 540\n\
         [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H000000FF,&H000000FF,0,0,{underline},{strikeout},100,100,0,0,1,{outline},{shadow},2,40,40,40,1\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
         Dialogue: 0,0:00:00.00,0:00:10.00,Default,,0,0,0,,Decorated subtitle\n"
    )
}

fn decorated_counts(document: &str) -> (usize, usize) {
    let track = parse_auto(document).unwrap();
    let bitmap = renderer()
        .render_track_at(&track, 1.0, 960, 540, &RenderOptions::default())
        .unwrap();
    let mut painted = 0;
    let mut red = 0;
    for pixel in bitmap.rgba().as_chunks::<4>().0 {
        if pixel[3] == 0 {
            continue;
        }
        painted += 1;
        if pixel[0] > 150 && pixel[1] < 100 && pixel[2] < 100 {
            red += 1;
        }
    }
    (painted, red)
}

#[test]
fn ass_outline_shadow_underline_and_strikeout_draw_extra_pixels() {
    let plain = decoration_document(0, 0, 0, 0);
    let decorated = decoration_document(1, 1, 3, 2);
    let (plain_pixels, plain_red) = decorated_counts(&plain);
    let (decorated_pixels, decorated_red) = decorated_counts(&decorated);

    assert!(plain_pixels > 200, "plain text missing: {plain_pixels}");
    assert_eq!(plain_red, 0, "no outline should mean no outline colour");
    assert!(
        decorated_pixels > plain_pixels + 200,
        "decorations/outline/shadow should add pixels: {plain_pixels} -> {decorated_pixels}"
    );
    assert!(
        decorated_red > 100,
        "outline/shadow should use the ASS outline colour: {decorated_red}"
    );
}

#[test]
fn ass_alignment_anchors_relative_to_pos() {
    let document = "[Script Info]\nScriptType: v4.00+\nPlayResX: 960\nPlayResY: 540\n\
        [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
        Dialogue: 0,0:00:00.00,0:00:10.00,Default,,0,0,0,,{\\an7\\pos(480,100)}Top left\n\
        Dialogue: 1,0:00:00.00,0:00:10.00,Default,,0,0,0,,{\\an3\\pos(720,490)}Bottom right\n";
    let track = parse_auto(document).unwrap();
    for (text, expected_x, expected_y, right) in [
        ("Top left", 480, 100, false),
        ("Bottom right", 720, 490, true),
    ] {
        let event = track
            .events()
            .iter()
            .find(|e| e.text.ends_with(text))
            .unwrap();
        let bitmap = renderer()
            .render_event(&track, event, 960, 540, &RenderOptions::default())
            .unwrap();
        let (x, y, width, height) = bitmap.content_bounds().unwrap();
        if right {
            assert!(
                (x + width).abs_diff(expected_x) < 60,
                "{text}: right edge {}",
                x + width
            );
            assert!(
                (y + height).abs_diff(expected_y) < 60,
                "{text}: bottom edge {}",
                y + height
            );
        } else {
            assert!(x.abs_diff(expected_x) < 60, "{text}: left edge {x}");
            assert!(y.abs_diff(expected_y) < 60, "{text}: top edge {y}");
        }
    }
}

#[test]
fn renders_1080p_and_4k_within_canvas() {
    let track = parse_auto(SRT_FIXTURE).unwrap();
    let hd = renderer()
        .render_track_at(&track, 1.5, 1920, 1080, &RenderOptions::default())
        .unwrap();
    let uhd = renderer()
        .render_track_at(&track, 1.5, 3840, 2160, &RenderOptions::default())
        .unwrap();

    let (hx, hy, hw, hh) = hd.content_bounds().unwrap();
    let (ux, uy, uw, uh) = uhd.content_bounds().unwrap();
    assert!(hy > 600 && hx + hw <= 1920 && hy + hh <= 1080);
    assert!(uy > 1200 && ux + uw <= 3840 && uy + uh <= 2160);
    assert!(
        uhd.non_transparent_pixels() > hd.non_transparent_pixels() * 3,
        "4K text should scale up: {} -> {}",
        hd.non_transparent_pixels(),
        uhd.non_transparent_pixels()
    );
}

#[test]
fn atlas_is_gpu_ready_and_reuses_baked_glyphs() {
    let track = parse_auto(&decoration_document(1, 1, 2, 1)).unwrap();
    let event = &track.events()[0];
    let mut renderer = renderer();
    let first = renderer.atlas_frame(&track, event, 960, 540).unwrap();
    let generation = renderer.atlas().generation();
    let second = renderer.atlas_frame(&track, event, 960, 540).unwrap();

    assert!(!first.glyphs.is_empty());
    assert!(
        !first.decorations.is_empty(),
        "underline/strikeout commands"
    );
    assert_eq!(first, second);
    assert_eq!(renderer.atlas().generation(), generation, "cache hit");

    let atlas = renderer.atlas();
    let size = atlas.size();
    assert_eq!(atlas.rgba().len(), size as usize * size as usize * 4);
    for glyph in &first.glyphs {
        for rect in [Some(glyph.body), glyph.outline].into_iter().flatten() {
            assert!(rect.x + rect.width <= size && rect.y + rect.height <= size);
            let (u0, v0, u1, v1) = rect.uv(size);
            assert!((0.0..=1.0).contains(&u0) && u0 <= u1 && v0 <= v1 && v1 <= 1.0);
        }
    }
    assert!(atlas.rgba().iter().skip(3).step_by(4).any(|&a| a > 0));
}

#[test]
fn repeated_1080p_frames_stay_within_a_generous_time_budget() {
    let track = parse_auto(ASS_FIXTURE).unwrap();
    let mut renderer = renderer();
    let start = Instant::now();
    for _ in 0..8 {
        let bitmap = renderer
            .render_track_at(&track, 2.2, 1920, 1080, &RenderOptions::default())
            .unwrap();
        assert_eq!(bitmap.pixels.len(), 1920 * 1080 * 4);
        renderer.atlas_track_at(&track, 2.2, 1920, 1080).unwrap();
    }
    let elapsed = start.elapsed();
    assert!(
        elapsed.as_secs() < 30,
        "8 x 1080p subtitle frames took {elapsed:?}"
    );
}

#[test]
fn png_probe_writes_a_valid_rgba_image() {
    let track = parse_auto(SRT_FIXTURE).unwrap();
    let bitmap = renderer()
        .render_track_at(&track, 1.5, 320, 180, &RenderOptions::default())
        .unwrap();
    let path = std::env::temp_dir().join(format!("nova-subtitle-probe-{}.png", std::process::id()));
    bitmap.write_png(&path).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).ok();
    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
    let width = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
    let height = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
    assert_eq!((width, height), (320, 180));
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

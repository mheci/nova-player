use nova_subtitle::{parse_auto, AtlasCommand, RenderOptions, Renderer};
use std::fs;
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const SRT_FIXTURE: &str = include_str!("../fixtures/basic.srt");
const ASS_FIXTURE: &str = include_str!("../fixtures/advanced.ass");

fn renderer() -> std::sync::MutexGuard<'static, Renderer> {
    std::env::set_var("NOVA_MUTE", "1");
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
    let mut r = renderer();
    assert!(r
        .render_track_at(&track, 1.5, u32::MAX, u32::MAX, &RenderOptions::default())
        .is_none());
    assert!(r.atlas_track_at(&track, 1.5, u32::MAX, u32::MAX).is_none());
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
    let outlined_only = decoration_document(0, 0, 3, 2);
    let decorated = decoration_document(1, 1, 3, 2);

    let (plain_pixels, plain_red) = decorated_counts(&plain);
    let (outlined_pixels, outlined_red) = decorated_counts(&outlined_only);
    let (decorated_pixels, decorated_red) = decorated_counts(&decorated);

    assert!(plain_pixels > 200, "plain text missing: {plain_pixels}");
    assert_eq!(plain_red, 0, "no outline should mean no outline colour");
    assert!(
        outlined_pixels > plain_pixels + 200,
        "outline/shadow should add pixels: {plain_pixels} -> {outlined_pixels}"
    );
    assert!(
        outlined_red > 100,
        "outline/shadow should use the ASS outline colour: {outlined_red}"
    );
    assert!(
        decorated_pixels > outlined_pixels + 80,
        "underline and strikeout must add pixels beyond outline/shadow alone: {outlined_pixels} -> {decorated_pixels}"
    );
    assert!(decorated_red >= outlined_red);
}

#[test]
fn translucent_primary_fill_does_not_bleed_outline_colour_into_interior() {
    // Translucent white primary (&H80FFFFFF), opaque pure-red outline (&H000000FF), zero shadow.
    let doc = "[Script Info]\nScriptType: v4.00+\nPlayResX: 960\nPlayResY: 540\n\
         [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Arial,120,&H80FFFFFF,&H000000FF,&H000000FF,&H00000000,-1,0,0,0,100,100,0,0,1,4,0,5,20,20,20,1\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
         Dialogue: 0,0:00:00.00,0:00:10.00,Default,,0,0,0,,IIII\n";
    let track = parse_auto(doc).unwrap();
    let bitmap = renderer()
        .render_track_at(&track, 1.0, 960, 540, &RenderOptions::default())
        .unwrap();

    // Interior translucent white pixels have R == G == B (~255) and alpha around ~127.
    // If the outline bled underneath the fill, every interior pixel would be tinted red (G/B << R)
    // with opaque alpha == 255.
    let mut pure_translucent_white_interior = 0usize;
    for pixel in bitmap.rgba().as_chunks::<4>().0 {
        let [r, g, b, a] = *pixel;
        if (100..=160).contains(&a) && r > 240 && g > 240 && b > 240 {
            pure_translucent_white_interior += 1;
        }
    }
    assert!(
        pure_translucent_white_interior > 100,
        "expected untinted translucent white interior pixels, got {pure_translucent_white_interior}"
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
    assert_eq!(
        first.commands.len(),
        first.glyphs.len() + first.decorations.len()
    );
    assert_eq!(first, second);
    assert_eq!(renderer.atlas().generation(), generation, "cache hit");

    let atlas = renderer.atlas();
    let size = atlas.size();
    assert_eq!(atlas.rgba().len(), size as usize * size as usize * 4);
    for glyph in &first.glyphs {
        for rect in [Some(glyph.body), glyph.outline, glyph.shadow]
            .into_iter()
            .flatten()
        {
            assert!(rect.x + rect.width <= size && rect.y + rect.height <= size);
            let (u0, v0, u1, v1) = rect.uv(size);
            assert!(
                (0.0..=1.0).contains(&u0)
                    && (0.0..=1.0).contains(&u1)
                    && (0.0..=1.0).contains(&v0)
                    && (0.0..=1.0).contains(&v1)
                    && u0 <= u1
                    && v0 <= v1,
                "UV out of bounds: ({u0}, {v0}, {u1}, {v1})"
            );
        }
    }
    assert!(atlas.rgba().iter().skip(3).step_by(4).any(|&a| a > 0));
}

#[test]
fn atlas_mid_frame_overflow_rebuilds_without_corrupting_earlier_glyphs() {
    std::env::set_var("NOVA_MUTE", "1");
    let mut small_renderer = Renderer::with_atlas_size(64);
    let doc = "1\n00:00:00,000 --> 00:00:05,000\nABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abcdefghijklmnopqrstuvwxyz\n";
    let track = parse_auto(doc).unwrap();
    let frame = small_renderer
        .atlas_track_at(&track, 1.0, 1280, 720)
        .expect("atlas grows/repacks cleanly on overflow");
    assert!(frame.glyphs.len() >= 30);

    let atlas = small_renderer.atlas();
    let size = atlas.size();
    let rgba = atlas.rgba();
    // Every glyph rect in the returned frame (including the very first glyph!) must
    // sample non-zero coverage in the final atlas texture.
    for (idx, glyph) in frame.glyphs.iter().enumerate() {
        let r = glyph.body;
        if r.width == 0 || r.height == 0 {
            continue;
        }
        let mut any_alpha = false;
        for dy in 0..r.height {
            for dx in 0..r.width {
                let off = (((r.y + dy) * size + (r.x + dx)) as usize) * 4 + 3;
                if rgba[off] > 0 {
                    any_alpha = true;
                    break;
                }
            }
            if any_alpha {
                break;
            }
        }
        assert!(any_alpha, "glyph {idx} rect {r:?} was erased by overflow");
    }
}

#[test]
fn atlas_commands_preserve_cross_layer_draw_order_and_clip_oversized_unpositioned_cues() {
    std::env::set_var("NOVA_MUTE", "1");
    // Layer 0 has underline decoration; Layer 1 overlaps on top with plain glyphs.
    let doc = "[Script Info]\nScriptType: v4.00+\nPlayResX: 320\nPlayResY: 180\n\
        [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
        Style: Under,Arial,28,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,1,0,100,100,0,0,1,0,0,2,10,10,10,1\n\
        Style: Top,Arial,28,&H0000FFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,0,0,2,10,10,10,1\n\
        [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
        Dialogue: 0,0:00:00.00,0:00:05.00,Under,,0,0,0,,WWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWW\n\
        Dialogue: 1,0:00:00.00,0:00:05.00,Top,,0,0,0,,Overlay\n";
    let track = parse_auto(doc).unwrap();
    let frame = renderer().atlas_track_at(&track, 1.0, 320, 180).unwrap();

    let last_decoration_pos = frame
        .commands
        .iter()
        .rposition(|c| matches!(c, AtlasCommand::Decoration(_)))
        .expect("layer 0 underline decoration");
    let last_glyph_pos = frame
        .commands
        .iter()
        .rposition(|c| matches!(c, AtlasCommand::Glyph(_)))
        .expect("layer 1 glyph");
    assert!(
        last_decoration_pos < last_glyph_pos,
        "layer 0 decorations must precede layer 1 glyphs in unified command stream"
    );

    // Every clipped glyph and decoration quad must lie strictly within 320x180.
    for g in &frame.glyphs {
        if g.body.width > 0 && g.body.height > 0 {
            let x0 = g.x + g.body.offset_x;
            let y0 = g.y + g.body.offset_y;
            assert!(x0 >= 0 && y0 >= 0, "unclipped glyph origin: ({x0}, {y0})");
            assert!(
                x0 + g.body.width as i32 <= 320 && y0 + g.body.height as i32 <= 180,
                "glyph extends past canvas"
            );
        }
    }
    for d in &frame.decorations {
        assert!(d.x >= 0 && d.y >= 0);
        assert!(d.x + d.width as i32 <= 320 && d.y + d.height as i32 <= 180);
    }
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
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "nova-subtitle-probe-test-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir(&dir).expect("create exclusive temp dir");
    let path = dir.join("probe.png");
    bitmap.write_png(&path).unwrap();
    let bytes = fs::read(&path).unwrap();
    let _ = fs::remove_dir_all(&dir);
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

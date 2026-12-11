use nova_subtitle::{
    discover_external_subtitles, parse_ass, parse_auto, parse_pgs, parse_vtt, scale_rgba_for_hdr,
    DocumentFormat, Renderer, Rgba, SubtitleCompositor, SubtitleDocument, SubtitleFormat,
    SubtitleRenderOptions, SubtitleSlot, PGS_SUP_MAGIC, PGS_TIMEBASE,
};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

fn renderer() -> std::sync::MutexGuard<'static, Renderer> {
    static RENDERER: OnceLock<Mutex<Renderer>> = OnceLock::new();
    RENDERER
        .get_or_init(|| Mutex::new(Renderer::new()))
        .lock()
        .expect("renderer mutex poisoned")
}

fn push_sup_segment(buf: &mut Vec<u8>, pts_secs: f64, seg_type: u8, payload: &[u8]) {
    let pts = (pts_secs * PGS_TIMEBASE).round() as u32;
    buf.extend_from_slice(&PGS_SUP_MAGIC);
    buf.extend_from_slice(&pts.to_be_bytes());
    buf.extend_from_slice(&0u32.to_be_bytes());
    buf.push(seg_type);
    buf.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    buf.extend_from_slice(payload);
}

fn build_synthetic_pgs(x: u16, y: u16, width: u16, height: u16, start: f64, end: f64) -> Vec<u8> {
    let mut sup = Vec::new();

    // PCS: 1920x1080, 1 object
    let mut pcs = Vec::new();
    pcs.extend_from_slice(&1920u16.to_be_bytes());
    pcs.extend_from_slice(&1080u16.to_be_bytes());
    pcs.push(0x10);
    pcs.extend_from_slice(&1u16.to_be_bytes());
    pcs.push(0x80); // Epoch Start
    pcs.push(0x00);
    pcs.push(0x00); // palette 0
    pcs.push(0x01); // 1 object
    pcs.extend_from_slice(&1u16.to_be_bytes());
    pcs.push(0x00); // window 0
    pcs.push(0x00); // not cropped
    pcs.extend_from_slice(&x.to_be_bytes());
    pcs.extend_from_slice(&y.to_be_bytes());
    push_sup_segment(&mut sup, start, 0x16, &pcs);

    // WDS: full frame window
    let mut wds = vec![1, 0];
    wds.extend_from_slice(&0u16.to_be_bytes());
    wds.extend_from_slice(&0u16.to_be_bytes());
    wds.extend_from_slice(&1920u16.to_be_bytes());
    wds.extend_from_slice(&1080u16.to_be_bytes());
    push_sup_segment(&mut sup, start, 0x17, &wds);

    // PDS: entry 1 = studio white opaque
    let pds = vec![0, 0, 1, 235, 128, 128, 255];
    push_sup_segment(&mut sup, start, 0x14, &pds);

    // ODS: solid white rectangle using 14-bit color run per row
    let mut rle = Vec::new();
    for _ in 0..height {
        rle.push(0x00);
        rle.push(0xC0 | ((width >> 8) as u8 & 0x3F));
        rle.push((width & 0xFF) as u8);
        rle.push(0x01);
        rle.push(0x00);
        rle.push(0x00);
    }
    let total_len = 4 + rle.len();
    let mut ods = Vec::new();
    ods.extend_from_slice(&1u16.to_be_bytes());
    ods.push(0);
    ods.push(0xC0); // single segment (first + last)
    ods.push(((total_len >> 16) & 0xFF) as u8);
    ods.push(((total_len >> 8) & 0xFF) as u8);
    ods.push((total_len & 0xFF) as u8);
    ods.extend_from_slice(&width.to_be_bytes());
    ods.extend_from_slice(&height.to_be_bytes());
    ods.extend_from_slice(&rle);
    push_sup_segment(&mut sup, start, 0x15, &ods);

    // END display set 1
    push_sup_segment(&mut sup, start, 0x80, &[]);

    // Clear display set at `end`
    let mut pcs_clear = Vec::new();
    pcs_clear.extend_from_slice(&1920u16.to_be_bytes());
    pcs_clear.extend_from_slice(&1080u16.to_be_bytes());
    pcs_clear.push(0x10);
    pcs_clear.extend_from_slice(&2u16.to_be_bytes());
    pcs_clear.push(0x00);
    pcs_clear.push(0x00);
    pcs_clear.push(0x00);
    pcs_clear.push(0x00);
    push_sup_segment(&mut sup, end, 0x16, &pcs_clear);
    push_sup_segment(&mut sup, end, 0x80, &[]);

    sup
}

#[test]
fn ass_move_fade_transform_clip_karaoke_and_drawing_render() {
    let script = r#"[Script Info]
ScriptType: v4.00+
PlayResX: 1920
PlayResY: 1080

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,72,&H00FFFFFF,&H000000FF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,3,2,5,40,40,40,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,{\an5\move(400,540,1520,540,0,2000)}Moving
Dialogue: 0,0:00:03.00,0:00:05.00,Default,,0,0,0,,{\an5\pos(960,540)\fad(1000,1000)}Fading
Dialogue: 0,0:00:06.00,0:00:08.00,Default,,0,0,0,,{\an5\pos(960,540)\clip(0,0,960,1080)}ClippedText
Dialogue: 0,0:00:09.00,0:00:11.00,Default,,0,0,0,,{\an5\pos(960,540)\iclip(0,0,960,1080)}InverseClip
Dialogue: 0,0:00:12.00,0:00:14.00,Default,,0,0,0,,{\an5\pos(960,540)\c&HFFFFFF&\2c&H0000FF&\kf200}KaraokeSweep
Dialogue: 0,0:00:15.00,0:00:17.00,Default,,0,0,0,,{\an5\pos(960,540)\fs40\t(0,2000,\fs120)}Grow
Dialogue: 0,0:00:18.00,0:00:20.00,Default,,0,0,0,,{\an5\pos(960,540)\bord0\shad0\c&H00FF00&\p1}m 0 0 l 200 0 200 100 0 100{\p0}
"#;
    let track = parse_ass(script).unwrap();
    let opts = SubtitleRenderOptions::default();
    let mut r = renderer();

    // 1. \move moves horizontally from left to right.
    let early = r
        .render_track_at_with_options(&track, 0.1, 960, 540, &opts)
        .unwrap();
    let late = r
        .render_track_at_with_options(&track, 1.9, 960, 540, &opts)
        .unwrap();
    let (early_x, _, _, _) = early.content_bounds().unwrap();
    let (late_x, _, _, _) = late.content_bounds().unwrap();
    assert!(
        late_x > early_x + 300,
        "\\move should shift text right: early_x={early_x}, late_x={late_x}"
    );

    // 2. \fad has lower peak alpha near cue start than at midpoint.
    let fade_start = r
        .render_track_at_with_options(&track, 3.1, 960, 540, &opts)
        .unwrap();
    let fade_mid = r
        .render_track_at_with_options(&track, 4.0, 960, 540, &opts)
        .unwrap();
    let max_alpha = |bm: &nova_subtitle::Bitmap| -> u8 {
        bm.rgba()
            .iter()
            .skip(3)
            .step_by(4)
            .copied()
            .max()
            .unwrap_or(0)
    };
    assert!(
        max_alpha(&fade_start) < max_alpha(&fade_mid) / 2,
        "\\fad should attenuate alpha near start"
    );

    // 3. \clip(0,0,960,1080) restricts painted pixels to left half of 960px canvas (x <= 480).
    let clipped = r
        .render_track_at_with_options(&track, 7.0, 960, 540, &opts)
        .unwrap();
    let (cx, _, cw, _) = clipped.content_bounds().unwrap();
    assert!(
        cx + cw <= 481,
        "\\clip should cut right half: cx={cx}, cw={cw}"
    );

    // 4. \iclip(0,0,960,1080) restricts painted pixels to right half (x >= 480).
    let iclipped = r
        .render_track_at_with_options(&track, 10.0, 960, 540, &opts)
        .unwrap();
    let (icx, _, _, _) = iclipped.content_bounds().unwrap();
    assert!(icx >= 479, "\\iclip should exclude left half: icx={icx}");

    // 5. \kf karaoke sweep transitions from red (\2c) to white (\1c) across the cue.
    let k_mid = r
        .render_track_at_with_options(&track, 13.0, 960, 540, &opts)
        .unwrap();
    let mut white_px = 0usize;
    let mut red_px = 0usize;
    for px in k_mid.rgba().as_chunks::<4>().0 {
        if px[3] > 200 {
            if px[0] > 220 && px[1] > 220 && px[2] > 220 {
                white_px += 1;
            } else if px[0] > 200 && px[1] < 40 && px[2] < 40 {
                red_px += 1;
            }
        }
    }
    assert!(
        white_px > 20 && red_px > 20,
        "\\kf midpoint should show both swept white ({white_px}) and unswept red ({red_px})"
    );

    // 6. \t(0,2000,\fs120) increases rendered height over time.
    let t_early = r
        .render_track_at_with_options(&track, 15.1, 960, 540, &opts)
        .unwrap();
    let t_late = r
        .render_track_at_with_options(&track, 16.9, 960, 540, &opts)
        .unwrap();
    let (_, _, _, h_early) = t_early.content_bounds().unwrap();
    let (_, _, _, h_late) = t_late.content_bounds().unwrap();
    assert!(
        h_late > h_early + 15,
        "\\t(\\fs120) should grow glyph height: h_early={h_early}, h_late={h_late}"
    );

    // 7. \p1 vector drawing renders green 100x50 box at 960x540 (half PlayRes).
    let draw_bm = r
        .render_track_at_with_options(&track, 19.0, 960, 540, &opts)
        .unwrap();
    let (_, _, dw, dh) = draw_bm.content_bounds().unwrap();
    assert!(
        (98..=102).contains(&dw),
        "expected ~100px box width, got {dw}"
    );
    assert!(
        (48..=52).contains(&dh),
        "expected ~50px box height, got {dh}"
    );
}

#[test]
fn true_stroked_outline_does_not_overblend_translucent_border() {
    // 50% translucent red outline (&H800000FF) with transparent fill (&HFF) and no shadow:
    // Old stamp-blitting stacked alpha up to ~255; true dilated mask keeps max alpha <= 128.
    let script = r#"[Script Info]
ScriptType: v4.00+
PlayResX: 1920
PlayResY: 1080

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,96,&HFF000000,&H00FFFFFF,&H800000FF,&HFF000000,0,0,0,0,100,100,0,0,1,6,0,5,40,40,40,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,O
"#;
    let track = parse_ass(script).unwrap();
    let bm = renderer()
        .render_track_at_with_options(&track, 1.0, 480, 270, &SubtitleRenderOptions::default())
        .unwrap();
    let max_a = bm
        .rgba()
        .iter()
        .skip(3)
        .step_by(4)
        .copied()
        .max()
        .unwrap_or(0);
    assert!(
        (115..=130).contains(&max_a),
        "single-pass dilated outline must preserve 50% alpha (~127), got {max_a}"
    );
}

#[test]
fn hdr_white_level_scaling_attenuates_rendered_text_and_pgs() {
    let srt = parse_auto("1\n00:00:00,000 --> 00:00:05,000\nHDR White Test\n").unwrap();
    let sdr_opts = SubtitleRenderOptions::default();
    let hdr_opts = SubtitleRenderOptions {
        sdr_white_nits: 203.0,
        hdr_peak_nits: 1000.0,
        ..SubtitleRenderOptions::default()
    };

    let sdr_bm = renderer()
        .render_track_at_with_options(&srt, 1.0, 640, 360, &sdr_opts)
        .unwrap();
    let hdr_bm = renderer()
        .render_track_at_with_options(&srt, 1.0, 640, 360, &hdr_opts)
        .unwrap();

    let max_r = |bm: &nova_subtitle::Bitmap| -> u8 {
        bm.rgba()
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[3] > 200)
            .map(|p| p[0])
            .max()
            .unwrap_or(0)
    };
    let sdr_max = max_r(&sdr_bm);
    let hdr_max = max_r(&hdr_bm);
    let expected_hdr_white = scale_rgba_for_hdr(Rgba::WHITE, &hdr_opts).r;
    assert_eq!(sdr_max, 255);
    assert!(
        hdr_max.abs_diff(expected_hdr_white) <= 2,
        "HDR white peak should match scaled white (~{expected_hdr_white}), got {hdr_max}"
    );
}

#[test]
fn unified_compositor_supports_dual_subtitles_delay_scale_pgs_and_generation_cache() {
    let primary_doc = SubtitleDocument::from_str_auto(
        "1\n00:00:01,000 --> 00:00:04,000\nPrimary Bottom Subtitle\n",
    )
    .unwrap();
    let secondary_vtt = SubtitleDocument::from_str_auto(
        "WEBVTT\n\n00:01.000 --> 00:04.000\nSecondary Top Subtitle\n",
    )
    .unwrap();
    assert_eq!(primary_doc.format(), DocumentFormat::Srt);
    assert_eq!(secondary_vtt.format(), DocumentFormat::WebVtt);

    let mut comp = SubtitleCompositor::new();
    comp.set_primary(Some(primary_doc));
    comp.set_secondary(Some(secondary_vtt));

    // Compose at t=2.0s: both primary (bottom) and secondary (top) active.
    let frame1 = comp.compose_at(2.0, 960, 540).unwrap().clone();
    assert_eq!(frame1.rects.len(), 2);
    let g1 = frame1.generation;
    assert!(g1 > 0);
    assert!(!frame1.is_empty());

    let primary_rect = frame1
        .rects
        .iter()
        .find(|r| r.slot == SubtitleSlot::Primary)
        .unwrap();
    let secondary_rect = frame1
        .rects
        .iter()
        .find(|r| r.slot == SubtitleSlot::Secondary)
        .unwrap();
    assert!(
        primary_rect.dst_y > 270,
        "primary should be in lower half: y={}",
        primary_rect.dst_y
    );
    assert!(
        secondary_rect.dst_y < 150,
        "secondary should be forced to upper half: y={}",
        secondary_rect.dst_y
    );

    // Static cache hit at t=2.5s: exact same cues => generation stays unchanged!
    let frame2 = comp.compose_at(2.5, 960, 540).unwrap();
    assert_eq!(frame2.generation, g1);

    // Timing delay (+1000ms): cue at 1..4s now appears at 2..5s, so t=1.5s is empty and t=4.5s is active!
    comp.set_delay_ms(1000);
    let delayed_early = comp.compose_at(1.5, 960, 540).unwrap();
    assert!(delayed_early.is_empty());
    assert!(delayed_early.generation > g1);

    let delayed_late = comp.compose_at(4.5, 960, 540).unwrap().clone();
    assert_eq!(delayed_late.rects.len(), 2);

    // Scaling up increases rendered rect height.
    comp.set_delay_ms(0);
    comp.set_scale(1.5);
    let scaled_frame = comp.compose_at(2.0, 960, 540).unwrap().clone();
    let scaled_primary = scaled_frame
        .rects
        .iter()
        .find(|r| r.slot == SubtitleSlot::Primary)
        .unwrap();
    assert!(
        scaled_primary.dst_height > primary_rect.dst_height + 6,
        "1.5x scale should enlarge subtitle height"
    );

    // PGS document as secondary (bottom-placed in .sup) automatically shifts to top region in dual mode!
    let pgs_bytes = build_synthetic_pgs(860, 950, 200, 40, 1.0, 4.0);
    let pgs_doc = SubtitleDocument::from_bytes(&pgs_bytes, Some("sup")).unwrap();
    assert_eq!(pgs_doc.format(), DocumentFormat::Pgs);
    assert!(pgs_doc.is_bitmap());

    comp.set_scale(1.0);
    comp.set_hdr_luminance(203.0, 1000.0);
    comp.set_secondary(Some(pgs_doc));
    let mixed = comp.compose_at(2.0, 960, 540).unwrap().clone();
    assert_eq!(mixed.rects.len(), 2);
    let pgs_rect = mixed
        .rects
        .iter()
        .find(|r| r.slot == SubtitleSlot::Secondary)
        .unwrap();
    assert!(
        pgs_rect.dst_y < 150,
        "secondary PGS bitmap should mirror to top region, got y={}",
        pgs_rect.dst_y
    );

    // Verify HDR attenuation reached the packed PGS atlas pixels too.
    let bm = mixed.to_bitmap(None).unwrap();
    let max_pgs_r = bm
        .rgba()
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| p[3] > 200)
        .map(|p| p[0])
        .max()
        .unwrap_or(0);
    assert!(
        max_pgs_r < 140,
        "HDR 1000-nit scaling should attenuate packed PGS white below 140, got {max_pgs_r}"
    );
}

#[test]
fn external_subtitle_auto_discovery_parses_formats_languages_and_flags() {
    let unique = format!(
        "nova-subtitle-discovery-test-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let root: PathBuf = std::env::temp_dir().join(unique);
    let subs_dir = root.join("Subs");
    let nested_dir = subs_dir.join("MyMovie");
    std::fs::create_dir_all(&nested_dir).unwrap();

    let media = root.join("MyMovie.mkv");
    std::fs::write(&media, b"fake-video").unwrap();

    // Matching sidecar files in same directory.
    std::fs::write(root.join("MyMovie.ass"), b"[Script Info]").unwrap();
    std::fs::write(root.join("MyMovie.en.default.srt"), b"").unwrap();
    std::fs::write(root.join("MyMovie.ja.forced.vtt"), b"WEBVTT").unwrap();
    std::fs::write(root.join("MyMovie.zh-Hans.sdh.sup"), b"PG").unwrap();
    // Matching subtitle inside Subs/<stem>/
    std::fs::write(nested_dir.join("3_Portuguese.pt-BR.srt"), b"").unwrap();
    // Unrelated files that MUST NOT match.
    std::fs::write(root.join("OtherMovie.en.srt"), b"").unwrap();
    std::fs::write(root.join("MyMovie.txt"), b"").unwrap();
    std::fs::write(root.join("MyMovieExtra.en.srt"), b"").unwrap();

    let discovered = discover_external_subtitles(&media);
    let _ = std::fs::remove_dir_all(&root);

    assert_eq!(discovered.len(), 5, "discovered: {discovered:?}");

    // Default track comes first.
    assert!(discovered[0].is_default);
    assert_eq!(discovered[0].language.as_deref(), Some("en"));
    assert_eq!(discovered[0].format, DocumentFormat::Srt);

    // Exact stem `.ass` comes second.
    assert_eq!(discovered[1].format, DocumentFormat::Ass);
    assert_eq!(discovered[1].language, None);

    // Check Japanese forced WebVTT.
    let ja = discovered
        .iter()
        .find(|d| d.language.as_deref() == Some("ja"))
        .unwrap();
    assert_eq!(ja.format, DocumentFormat::WebVtt);
    assert!(ja.is_forced);

    // Check Chinese Simplified SDH PGS.
    let zh = discovered
        .iter()
        .find(|d| d.language.as_deref() == Some("zh-Hans"))
        .unwrap();
    assert_eq!(zh.format, DocumentFormat::Pgs);
    assert!(zh.is_sdh);

    // Check nested Subs/<stem>/ Portuguese.
    let pt = discovered
        .iter()
        .find(|d| d.language.as_deref() == Some("pt") || d.language.as_deref() == Some("pt-BR"))
        .unwrap();
    assert_eq!(pt.format, DocumentFormat::Srt);
}

#[test]
fn pgs_cropping_and_webvtt_auto_detection_work() {
    // WebVTT auto-detection via parse_auto
    let vtt = parse_auto("WEBVTT\n\n00:01.000 --> 00:02.500\nHello VTT\n").unwrap();
    assert_eq!(vtt.format(), SubtitleFormat::WebVtt);
    assert_eq!(vtt.events().len(), 1);
    assert_eq!(
        parse_vtt("WEBVTT\n\n00:01.000 --> 00:02.500\nHi\n")
            .unwrap()
            .events()
            .len(),
        1
    );

    // Synthetic PGS with cropped object (4x4 object cropped to 2x2)
    let mut sup = Vec::new();
    let mut pcs = Vec::new();
    pcs.extend_from_slice(&1920u16.to_be_bytes());
    pcs.extend_from_slice(&1080u16.to_be_bytes());
    pcs.push(0x10);
    pcs.extend_from_slice(&1u16.to_be_bytes());
    pcs.push(0x80);
    pcs.push(0x00);
    pcs.push(0x00);
    pcs.push(0x01); // 1 object
    pcs.extend_from_slice(&7u16.to_be_bytes()); // object id 7
    pcs.push(0x00);
    pcs.push(0x40); // cropped flag!
    pcs.extend_from_slice(&50u16.to_be_bytes()); // screen x
    pcs.extend_from_slice(&60u16.to_be_bytes()); // screen y
    pcs.extend_from_slice(&1u16.to_be_bytes()); // crop x=1
    pcs.extend_from_slice(&1u16.to_be_bytes()); // crop y=1
    pcs.extend_from_slice(&2u16.to_be_bytes()); // crop w=2
    pcs.extend_from_slice(&2u16.to_be_bytes()); // crop h=2
    push_sup_segment(&mut sup, 2.0, 0x16, &pcs);

    let pds = vec![0, 0, 1, 235, 128, 128, 255];
    push_sup_segment(&mut sup, 2.0, 0x14, &pds);

    let rle = [
        0x00, 0x84, 0x01, 0x00, 0x00, // row 0
        0x00, 0x84, 0x01, 0x00, 0x00, // row 1
        0x00, 0x84, 0x01, 0x00, 0x00, // row 2
        0x00, 0x84, 0x01, 0x00, 0x00, // row 3
    ];
    let total_len = 4 + rle.len();
    let mut ods = Vec::new();
    ods.extend_from_slice(&7u16.to_be_bytes());
    ods.push(0);
    ods.push(0xC0);
    ods.push(((total_len >> 16) & 0xFF) as u8);
    ods.push(((total_len >> 8) & 0xFF) as u8);
    ods.push((total_len & 0xFF) as u8);
    ods.extend_from_slice(&4u16.to_be_bytes());
    ods.extend_from_slice(&4u16.to_be_bytes());
    ods.extend_from_slice(&rle);
    push_sup_segment(&mut sup, 2.0, 0x15, &ods);
    push_sup_segment(&mut sup, 2.0, 0x80, &[]);

    let pgs = parse_pgs(&sup).unwrap();
    assert_eq!(pgs.cues.len(), 1);
    let rect = &pgs.cues[0].rects[0];
    assert_eq!((rect.x, rect.y, rect.width, rect.height), (50, 60, 2, 2));
    assert_eq!(rect.rgba.len(), 2 * 2 * 4);
    assert_eq!(&rect.rgba[0..4], &[255, 255, 255, 255]);
}

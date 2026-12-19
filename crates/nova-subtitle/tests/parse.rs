use nova_subtitle::{parse_ass, parse_auto, parse_srt, Rgba, SubtitleFormat};

const ASS_FIXTURE: &str = include_str!("../fixtures/advanced.ass");
const SRT_FIXTURE: &str = include_str!("../fixtures/basic.srt");

#[test]
fn time_lookup_handles_gaps_boundaries_and_overlaps() {
    let srt = parse_auto(SRT_FIXTURE).unwrap();
    assert_eq!(srt.format(), SubtitleFormat::Srt);
    assert!(srt.active_at(0.49).is_empty());
    assert_eq!(srt.active_at(0.5).len(), 1);
    assert_eq!(srt.active_at(2.2).len(), 2);
    assert!(srt.active_at(4.0).is_empty());
    assert_eq!(srt.active_at(4.5).len(), 1);

    let ass = parse_auto(ASS_FIXTURE).unwrap();
    assert_eq!(ass.format(), SubtitleFormat::Ass);
    let active = ass.active_at(2.2);
    assert_eq!(active.len(), 2);
    assert_eq!(active[0].layer, 0);
    assert_eq!(active[1].layer, 1);
}

#[test]
fn ass_style_table_and_event_inheritance() {
    let track = parse_ass(ASS_FIXTURE).unwrap();
    let banner = track.style("Banner").unwrap();
    assert_eq!(banner.font_name, "Verdana");
    assert_eq!(banner.font_size, 72.0);
    assert_eq!(banner.primary_colour, Rgba::rgb(255, 255, 0));
    assert!(banner.bold);
    assert_eq!(banner.margin_l, 40.0);

    let event = track
        .events()
        .iter()
        .find(|event| event.style == "Banner")
        .unwrap();
    let inherited = track.style_for(event);
    assert_eq!(inherited.name, "Banner");
    assert_eq!(inherited.font_size, 72.0);

    let unknown = nova_subtitle::Event {
        style: "does-not-exist".into(),
        ..event.clone()
    };
    assert_eq!(track.style_for(&unknown).name, "Default");
}

#[test]
fn inline_tags_and_line_breaks() {
    let track = parse_ass(ASS_FIXTURE).unwrap();
    let style = track.default_style();
    let parsed = nova_subtitle::parse_ass_text(
        r"{\i1}Italic{\i0} {\b1}bold{\b0} {\c&H0000FF&}red{\c&HFFFFFF&} {\fs90}big\Nnext",
        style,
        track.styles(),
    );
    assert_eq!(parsed.spans.len(), 7);

    let italic = parsed
        .spans
        .iter()
        .find(|span| span.text == "Italic")
        .unwrap();
    assert_eq!(italic.italic, Some(true));
    let bold = parsed
        .spans
        .iter()
        .find(|span| span.text == "bold")
        .unwrap();
    assert_eq!(bold.bold, Some(true));
    let red = parsed.spans.iter().find(|span| span.text == "red").unwrap();
    assert_eq!(red.colour, Some(Rgba::rgb(255, 0, 0)));
    let big = parsed
        .spans
        .iter()
        .find(|span| span.text.starts_with("big"))
        .unwrap();
    assert_eq!(big.font_size, Some(90.0));
    assert!(parsed.spans.iter().any(|span| span.text.contains('\n')));

    let positioned =
        nova_subtitle::parse_ass_text(r"{\an8\pos(960,120)}Top banner", style, track.styles());
    assert_eq!(positioned.alignment.unwrap().numpad(), 8);
    assert_eq!(positioned.position, Some((960.0, 120.0)));
}

#[test]
fn ass_style_captures_decorations_colours_and_geometry() {
    std::env::set_var("NOVA_MUTE", "1");
    let track = parse_ass(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 1280\nPlayResY: 720\n\
         [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Deco,Arial,54,&H0000FF00,&H000000FF,&H00FF0000,&H80000000,-1,1,1,1,100,100,0,0,1,4,2,7,10,20,30,1\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Deco,,0,0,0,,Text\n",
    )
    .unwrap();
    let style = track.style("Deco").unwrap();
    assert_eq!(track.play_res(), (1280.0, 720.0));
    assert_eq!(style.primary_colour, Rgba::rgb(0, 255, 0));
    assert_eq!(style.outline_colour, Rgba::rgb(0, 0, 255));
    assert_eq!(style.back_colour, Rgba::with_alpha(0, 0, 0, 127));
    assert_eq!((style.outline, style.shadow), (4.0, 2.0));
    assert_eq!(style.alignment.numpad(), 7);
    assert_eq!(
        (style.margin_l, style.margin_r, style.margin_v),
        (10.0, 20.0, 30.0)
    );
    assert!(style.bold && style.italic && style.underline && style.strikeout);
}

#[test]
fn reports_parse_errors_with_lines() {
    let srt = parse_srt("1\nnot a timestamp\nHi\n").unwrap_err();
    assert_eq!(srt.line(), 2);

    let ass = parse_ass(
        "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,bad,0:00:02.00,Default,,0,0,0,,Hi\n",
    )
    .unwrap_err();
    assert_eq!(ass.line(), 3);

    let bad_style = parse_ass(
        "[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour\nStyle: Default,Arial,60,not-a-colour\n",
    )
    .unwrap_err();
    assert_eq!(bad_style.line(), 3);
    assert!(bad_style.message().contains("colour"));
}

#[test]
fn malformed_documents_do_not_panic() {
    let documents = [
        "",
        "\u{feff}",
        "1\n00:00:01,000 --> 00:00:02,000",
        "1\n00:00:01,000 --> 00:00:02,000\n{\\b1}open brace",
        "00:00:99,000 --> 00:00:100,000\nbad ranges",
        "[Script Info]\nScriptType: v4.00+\n[V4+ Styles]\nStyle:\n[Events]\nDialogue:,,,,",
        "[Events]\nFormat: Layer, Start, End, Text\nDialogue: 0,0:00:01.00,0:00:02.00,{\\pos(}x",
        "[V4 Styles]\nFormat: Name, Fontname, Fontsize\nStyle: Default,Arial,-10",
        "{\\an99\\fs-1\\c&HZZ&}text",
    ];

    for document in documents {
        if let Ok(track) = parse_auto(document) {
            for event in track.events() {
                assert!(event.start.is_finite());
                assert!(event.end.is_finite());
            }
        }
    }
}

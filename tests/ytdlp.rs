use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use nova_player::settings::BackendKind;
use nova_player::ytdlp::{
    available_qualities, fetch_metadata, find_ytdlp, is_supported_url, mpv_args, mpv_playback_args,
    normalize_url, parse_metadata, parse_resolved_stream, prepare_url_prompt, sanitize_title,
    CancelToken, Quality, QualityChoice, QualityPrompt, YtdlpConfig,
};
use serde_json::{json, Value};

const URL: &str = "https://example.com/watch?v=abc123";

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        loop {
            let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "nova-player-ytdlp-{label}-{}-{id}",
                std::process::id()
            ));
            match std::fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("create temp directory: {error}"),
            }
        }
    }

    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn config_with_path(path: PathBuf) -> YtdlpConfig {
    YtdlpConfig {
        path: path.display().to_string(),
        ..YtdlpConfig::default()
    }
}

fn format(id: &str, height: Option<u64>, video: bool, audio: bool, protocol: &str) -> Value {
    json!({
        "format_id": id,
        "height": height,
        "width": height.map(|height| height * 16 / 9),
        "vcodec": if video { "h264" } else { "none" },
        "acodec": if audio { "aac" } else { "none" },
        "ext": "mp4",
        "protocol": protocol,
        "filesize": 10_000_000,
        "tbr": height.unwrap_or(128) as f64,
        "url": format!("https://media.example.com/{id}.mp4"),
    })
}

fn mixed_metadata() -> Value {
    let mut requested_only = format("req480", Some(480), true, true, "https");
    requested_only["format_id"] = json!("req480");
    json!({
        "title": "Example title",
        "duration": 125.75,
        "uploader": "Example uploader",
        "webpage_url": URL,
        "thumbnail": "https://example.com/thumb.jpg",
        "is_live": true,
        "formats": [
            format("p1080", Some(1080), true, true, "https"),
            format("p720", Some(720), true, true, "https"),
            format("dash2160", Some(2160), true, false, "http_dash_segments"),
            format("aac", None, false, true, "https"),
            format("mystery", None, true, true, "https"),
            format("zeroheight", Some(0), true, true, "https"),
            {
                "format_id": "drm4320", "height": 4320, "vcodec": "h264", "acodec": "aac",
                "protocol": "https", "url": "https://media.example.com/drm", "has_drm": true
            },
            {
                "format_id": "story", "height": 1440, "vcodec": "none", "acodec": "none",
                "protocol": "https", "url": "https://media.example.com/story", "is_storyboard": true
            },
            {
                "format_id": "premium", "height": 1440, "vcodec": "h264", "acodec": "aac",
                "protocol": "https", "url": "https://media.example.com/premium", "availability": "premium_only"
            },
            {
                "format_id": "broken", "height": 1440, "vcodec": "h264", "acodec": "aac",
                "protocol": "https", "url": "https://media.example.com/broken", "broken": true
            },
            {
                "format_id": "fragmented-broken", "height": 1440, "vcodec": "h264", "acodec": "aac",
                "protocol": "https", "url": "https://media.example.com/fragmented", "fragmented_broken": true
            },
            {
                "format_id": "nourl", "height": 1440, "vcodec": "h264", "acodec": "aac", "protocol": "https"
            },
            {
                "format_id": "fileurl", "height": 1440, "vcodec": "h264", "acodec": "aac",
                "protocol": "https", "url": "file:///tmp/not-network.mp4"
            },
            {
                "format_id": "unknown", "height": 1440, "vcodec": "h264", "acodec": "aac",
                "protocol": "unknown", "url": "https://media.example.com/unknown"
            },
            {
                "format_id": "bad/id", "height": 1440, "vcodec": "h264", "acodec": "aac",
                "protocol": "https", "url": "https://media.example.com/bad-id"
            },
            {
                "format_id": "--", "height": 1440, "vcodec": "h264", "acodec": "aac",
                "protocol": "https", "url": "https://media.example.com/option-like-id"
            },
            {
                "format_id": "-f", "height": 1440, "vcodec": "h264", "acodec": "aac",
                "protocol": "https", "url": "https://media.example.com/short-option-id"
            }
        ],
        "requested_formats": [
            requested_only,
            format("p1080", Some(1080), true, true, "https")
        ]
    })
}

fn choice(choices: &[QualityChoice], quality: Quality) -> &QualityChoice {
    choices
        .iter()
        .find(|choice| choice.quality == quality)
        .unwrap_or_else(|| panic!("missing {quality:?} in {choices:?}"))
}

#[test]
fn url_detection_trims_and_accepts_only_http_urls() {
    for url in [
        "https://example.com/watch?v=a&b=c",
        " \n\thttp://localhost:8080/video.mp4\r\n",
        "HTTPS://example.com/video",
        "http://[::1]:8090/media",
        "https://example.com/a_(b)?next=https%3A%2F%2Fexample.com#part",
        "https://example.com/video?name=a%7Cb",
    ] {
        assert!(is_supported_url(url), "should accept {url:?}");
    }
    assert_eq!(
        normalize_url("  https://example.com/watch?v=a&b=c \n").unwrap(),
        "https://example.com/watch?v=a&b=c"
    );
}

#[test]
fn url_detection_rejects_paths_commands_and_malformed_urls() {
    for input in [
        "",
        "video.mp4",
        r"C:\media\video.mp4",
        r"\\server\share\video.mp4",
        "file:///C:/media/video.mp4",
        "ftp://example.com/video",
        "javascript:alert(1)",
        "cmd.exe /c start https://example.com",
        "https://example.com/watch && calc.exe",
        "https://example.com/watch&&calc.exe",
        "https://example.com/$(calc.exe)",
        "https://example.com/video;calc.exe",
        "https://example.com/video|calc.exe",
        "https://example.com/a b",
        "https://example.com/a\nb",
        "https://user:password@example.com/video",
        r"https://example.com\@evil.example/video",
        "https://",
        "https:///video",
        "https://exa mple.com/video",
        "https://example.com:99999/video",
        "https://example.com:/video",
        "https://-example.com/video",
        "https://example..com/video",
    ] {
        assert!(!is_supported_url(input), "should reject {input:?}");
    }
}

#[test]
fn metadata_parses_fields_and_sanitizes_title() {
    let info = parse_metadata(
        &json!({
            "title": "  First\nline\t\u{202e}second  ",
            "duration": 42.25,
            "uploader": " Uploader\nname ",
            "is_live": true,
            "webpage_url": URL,
            "thumbnail": "https://example.com/t.jpg",
            "formats": [format("prog", Some(720), true, true, "https")]
        })
        .to_string(),
    )
    .unwrap();
    assert_eq!(info.title, "First line second");
    assert_eq!(info.duration_secs, Some(42.25));
    assert_eq!(info.uploader.as_deref(), Some("Uploader name"));
    assert!(info.is_live);
    assert_eq!(info.webpage_url.as_deref(), Some(URL));
    assert!(info.direct_formats_available);
    assert_eq!(info.formats[0].height, Some(720));
    assert!(info.formats[0].has_video && info.formats[0].has_audio);
    assert!(!info.formats[0].is_audio_only);
}

#[test]
fn metadata_tolerates_missing_and_bad_optional_scalars() {
    let empty = parse_metadata("{}").unwrap();
    assert_eq!(empty, Default::default());
    assert_eq!(empty.display_title(), "Untitled video");
    assert!(available_qualities(&empty, BackendKind::Native).is_err());

    let info = parse_metadata(
        &json!({
            "duration": -1,
            "is_live": "yes",
            "uploader": null,
            "webpage_url": "",
            "formats": [format("audio", None, false, true, "https")]
        })
        .to_string(),
    )
    .unwrap();
    assert_eq!(info.duration_secs, None);
    assert!(!info.is_live);
    assert_eq!(info.uploader, None);
    assert_eq!(info.webpage_url, None);
    assert!(!info.direct_formats_available);
}

#[test]
fn metadata_rejects_garbage_non_objects_and_unsafe_urls() {
    assert!(parse_metadata("not json")
        .unwrap_err()
        .contains("invalid metadata JSON"));
    assert!(parse_metadata("[]").unwrap_err().contains("JSON object"));
    assert!(parse_metadata(r#"{"title": 7}"#)
        .unwrap_err()
        .contains("title"));
    assert!(parse_metadata(r#"{"webpage_url":"file:///tmp/x"}"#)
        .unwrap_err()
        .contains("webpage_url"));
    assert!(parse_metadata(r#"{"thumbnail":"https://example.com/a b"}"#)
        .unwrap_err()
        .contains("thumbnail"));
}

#[test]
fn metadata_rejects_playlist_shapes_instead_of_streaming_an_entry() {
    for metadata in [
        json!({"_type": "playlist", "title": "Playlist"}),
        json!({"_type": "playlist", "entries": []}),
        json!({"entries": [format("first", Some(720), true, true, "https")]}),
        json!({
            "_type": "compat_list",
            "entries": [format("first", Some(720), true, true, "https")]
        }),
    ] {
        let error = parse_metadata(&metadata.to_string()).unwrap_err();
        assert!(error.contains("playlist"), "{error}");
        assert!(error.contains("single-video URL"), "{error}");
    }

    let single = parse_metadata(
        &json!({
            "_type": "video",
            "entries": null,
            "formats": [format("only", Some(720), true, true, "https")]
        })
        .to_string(),
    )
    .unwrap();
    assert_eq!(single.formats.len(), 1);
}

#[test]
fn live_status_handles_live_scheduled_and_post_live_vod() {
    let live = parse_metadata(
        &json!({
            "is_live": false,
            "live_status": "IS_LIVE",
            "duration": null,
            "formats": [format("live-hls", Some(720), true, true, "m3u8")]
        })
        .to_string(),
    )
    .unwrap();
    assert!(live.is_live);
    assert_eq!(live.duration_secs, None);

    for status in ["post_live", "was_live", "not_live"] {
        let vod = parse_metadata(
            &json!({
                "is_live": true,
                "live_status": status,
                "duration": 125.0,
                "formats": [format("vod", Some(720), true, true, "https")]
            })
            .to_string(),
        )
        .unwrap();
        assert!(!vod.is_live, "{status}");
        assert_eq!(vod.duration_secs, Some(125.0));
    }

    for metadata in [
        json!({"live_status": "is_upcoming", "title": "Premiere"}),
        json!({"availability": "upcoming", "title": "Scheduled"}),
    ] {
        let error = parse_metadata(&metadata.to_string()).unwrap_err();
        assert!(error.contains("scheduled premiere"), "{error}");
        assert!(error.contains("wait until it starts"), "{error}");
    }
}

#[test]
fn title_sanitization_is_bounded() {
    assert_eq!(sanitize_title(" \nA\t\tB\u{2066}C "), "A B C");
    assert_eq!(sanitize_title("\u{202e}\u{202c}"), "");
    assert_eq!(sanitize_title(&"x".repeat(1000)).len(), 512);
}

#[test]
fn mixed_formats_are_filtered_and_requested_formats_are_deduplicated() {
    let info = parse_metadata(&mixed_metadata().to_string()).unwrap();
    let ids: Vec<&str> = info
        .formats
        .iter()
        .map(|format| format.format_id.as_str())
        .collect();
    assert_eq!(
        ids,
        [
            "p1080",
            "p720",
            "dash2160",
            "aac",
            "mystery",
            "zeroheight",
            "req480"
        ]
    );
    let dash = info
        .formats
        .iter()
        .find(|format| format.format_id == "dash2160")
        .unwrap();
    assert!(dash.has_video && !dash.has_audio && !dash.is_audio_only);
    assert_eq!(dash.vcodec, "h264");
    assert_eq!(dash.acodec, "none");
    let audio = info
        .formats
        .iter()
        .find(|format| format.format_id == "aac")
        .unwrap();
    assert!(audio.is_audio_only && !audio.has_video && audio.has_audio);
    assert_eq!(audio.vcodec, "none");
    assert!(info
        .formats
        .iter()
        .find(|format| format.format_id == "zeroheight")
        .unwrap()
        .height
        .is_none());
}

#[test]
fn mpv_choices_include_only_actual_distinct_heights_and_exact_ids() {
    let info = parse_metadata(&mixed_metadata().to_string()).unwrap();
    let choices = available_qualities(&info, BackendKind::Mpv).unwrap();
    assert_eq!(
        choices
            .iter()
            .map(|choice| choice.height)
            .collect::<Vec<_>>(),
        [
            Some(2160),
            Some(2160),
            Some(1080),
            Some(720),
            Some(480),
            None
        ]
    );
    assert_eq!(choices[0].label, "Best available");
    assert_eq!(choices[0].mpv_selector().unwrap(), "dash2160+aac");
    assert_eq!(
        choice(&choices, Quality::P2160).label,
        "2160p (3840x2160, mp4)"
    );
    assert_eq!(
        choice(&choices, Quality::P2160).mpv_selector().unwrap(),
        "dash2160+aac"
    );
    assert_eq!(
        choice(&choices, Quality::P1080).mpv_selector().unwrap(),
        "p1080"
    );
    assert_eq!(
        choice(&choices, Quality::P720).mpv_selector().unwrap(),
        "p720"
    );
    assert_eq!(
        choice(&choices, Quality::P480).mpv_selector().unwrap(),
        "req480"
    );
    assert_eq!(
        choice(&choices, Quality::AudioOnly).mpv_selector().unwrap(),
        "aac"
    );
    assert!(choices
        .iter()
        .all(|choice| choice.quality != Quality::P1440));
}

#[test]
fn native_choices_exclude_dash_video_only_and_never_concatenate() {
    let info = parse_metadata(&mixed_metadata().to_string()).unwrap();
    let choices = available_qualities(&info, BackendKind::Native).unwrap();
    assert_eq!(
        choices
            .iter()
            .map(|choice| choice.height)
            .collect::<Vec<_>>(),
        [Some(1080), Some(1080), Some(720), Some(480), None]
    );
    assert_eq!(
        choice(&choices, Quality::Best).native_selector().unwrap(),
        "p1080"
    );
    assert_eq!(
        choice(&choices, Quality::P1080).native_selector().unwrap(),
        "p1080"
    );
    assert_eq!(
        choice(&choices, Quality::P720).native_selector().unwrap(),
        "p720"
    );
    assert_eq!(
        choice(&choices, Quality::P480).native_selector().unwrap(),
        "req480"
    );
    assert_eq!(
        choice(&choices, Quality::AudioOnly)
            .native_selector()
            .unwrap(),
        "aac"
    );
    assert!(choices
        .iter()
        .all(|choice| !choice.native_selector().unwrap().contains('+')));
    assert!(choices
        .iter()
        .all(|choice| choice.quality != Quality::P2160));
}

#[test]
fn hls_dash_and_fragmented_formats_are_usable_only_on_the_right_backend() {
    let mut progressive = format("prog720", Some(720), true, true, "https");
    progressive["fragmented"] = json!(true);
    progressive["filesize"] = Value::Null;
    let mut hls = format("hls1080", Some(1080), true, true, "m3u8");
    hls.as_object_mut().unwrap().remove("filesize");
    let mut hls_audio = format("hls-audio", None, false, true, "m3u8_native");
    hls_audio["ext"] = json!("m4a");
    let mut dash_audio = format("dash-audio", None, false, true, "http_dash_segments");
    dash_audio["tbr"] = json!(192.0);
    let info = parse_metadata(
        &json!({
            "is_live": true,
            "formats": [
                progressive,
                hls,
                hls_audio,
                format("dash2160", Some(2160), true, false, "http_dash_segments"),
                format("dash-combined", Some(1440), true, true, "http_dash_segments"),
                dash_audio
            ]
        })
        .to_string(),
    )
    .unwrap();
    assert!(info.direct_formats_available);
    assert!(info
        .formats
        .iter()
        .filter(|format| matches!(format.format_id.as_str(), "prog720" | "hls1080"))
        .all(|format| format.filesize.is_none()));

    let native = available_qualities(&info, BackendKind::Native).unwrap();
    assert_eq!(native[0].native_selector().unwrap(), "hls1080");
    assert_eq!(
        choice(&native, Quality::P720).native_selector().unwrap(),
        "prog720"
    );
    assert_eq!(
        choice(&native, Quality::AudioOnly)
            .native_selector()
            .unwrap(),
        "hls-audio"
    );
    assert!(native
        .iter()
        .all(|choice| !matches!(choice.quality, Quality::P1440 | Quality::P2160)));

    let mpv = available_qualities(&info, BackendKind::Mpv).unwrap();
    assert_eq!(mpv[0].mpv_selector().unwrap(), "dash2160+dash-audio");
    assert_eq!(
        choice(&mpv, Quality::P1440).mpv_selector().unwrap(),
        "dash-combined"
    );
    assert!(choice(&mpv, Quality::P1440).native_selector().is_err());
    assert_eq!(
        choice(&mpv, Quality::AudioOnly).mpv_selector().unwrap(),
        "dash-audio"
    );
    assert!(choice(&mpv, Quality::AudioOnly).native_selector().is_err());
}

#[test]
fn same_height_choices_select_the_best_actual_format() {
    let mut low = format("low1080", Some(1080), true, true, "https");
    let mut high = format("high1080", Some(1080), true, true, "https");
    low["tbr"] = json!(1500);
    high["tbr"] = json!(6000);
    let info = parse_metadata(&json!({"formats": [low, high]}).to_string()).unwrap();
    for backend in [BackendKind::Native, BackendKind::Mpv] {
        let choices = available_qualities(&info, backend).unwrap();
        assert_eq!(
            choice(&choices, Quality::P1080).native_selector().unwrap(),
            "high1080"
        );
        assert_eq!(
            choice(&choices, Quality::P1080).mpv_selector().unwrap(),
            "high1080"
        );
    }
}

#[test]
fn mpv_extra_args_cannot_override_the_selected_format() {
    let temp = TempDir::new("reserved-format");
    let executable = temp.join("yt-dlp.exe");
    std::fs::write(&executable, b"not executed").unwrap();
    let config = YtdlpConfig {
        extra_args: vec!["--format=best".into()],
        ..config_with_path(executable)
    };
    let info = parse_metadata(
        &json!({"formats": [format("prog", Some(720), true, true, "https")]}).to_string(),
    )
    .unwrap();
    let choices = available_qualities(&info, BackendKind::Mpv).unwrap();
    assert!(mpv_args(&config, choice(&choices, Quality::Best))
        .unwrap_err()
        .contains("exact format"));
}

#[test]
fn invalid_or_missing_heights_do_not_invent_resolutions() {
    let metadata = json!({
        "formats": [
            format("zero", Some(0), true, true, "https"),
            format("huge", Some(99_999), true, true, "https"),
            {
                "format_id": "negative", "height": -1, "vcodec": "h264", "acodec": "aac",
                "protocol": "https", "url": "https://media.example.com/negative"
            },
            {
                "format_id": "string-height", "height": "1080", "vcodec": "h264", "acodec": "aac",
                "protocol": "https", "url": "https://media.example.com/string-height"
            },
            format("audio", None, false, true, "https")
        ]
    });
    let info = parse_metadata(&metadata.to_string()).unwrap();
    assert!(info
        .formats
        .iter()
        .filter(|format| format.has_video)
        .all(|format| format.height.is_none()));
    for backend in [BackendKind::Native, BackendKind::Mpv] {
        let choices = available_qualities(&info, backend).unwrap();
        assert_eq!(choices.len(), 2);
        assert_eq!(choices[0].label, "Best available");
        assert_eq!(choices[1].label, "Audio only");
        assert!(choices.iter().all(|choice| choice.height.is_none()));
    }
}

#[test]
fn odd_heights_and_unknown_filesizes_keep_stable_exact_choices() {
    let mut odd1081 = format("odd1081", Some(1081), true, true, "https");
    odd1081["tbr"] = json!(900.0);
    odd1081["filesize"] = Value::Null;
    let mut odd1079 = format("odd1079", Some(1079), true, true, "https");
    odd1079["tbr"] = json!(800.0);
    odd1079.as_object_mut().unwrap().remove("filesize");
    let info = parse_metadata(
        &json!({"formats": [odd1079, odd1081, format("audio", None, false, true, "https")]})
            .to_string(),
    )
    .unwrap();
    assert!(info
        .formats
        .iter()
        .filter(|format| format.has_video)
        .all(|format| format.filesize.is_none()));
    for backend in [BackendKind::Native, BackendKind::Mpv] {
        let choices = available_qualities(&info, backend).unwrap();
        assert_eq!(
            choices
                .iter()
                .map(|choice| choice.height)
                .collect::<Vec<_>>(),
            [Some(1081), Some(1081), Some(1079), None]
        );
        let selected = choice(&choices, Quality::Height(1081));
        assert_eq!(selected.native_selector().unwrap(), "odd1081");
        assert_eq!(selected.mpv_selector().unwrap(), "odd1081");
        assert_eq!(selected.label, "1081p (1921x1081, mp4)");
        assert_eq!(
            choice(&choices, Quality::Height(1079)).label,
            "1079p (1918x1079, mp4)"
        );
    }
}

#[test]
fn no_usable_formats_return_retryable_errors_not_empty_prompts() {
    let empty = parse_metadata("{}").unwrap();
    assert!(available_qualities(&empty, BackendKind::Mpv)
        .unwrap_err()
        .contains("refresh/retry"));

    let dash_only = parse_metadata(
        &json!({"formats": [format("video2160", Some(2160), true, false, "http_dash_segments")]})
            .to_string(),
    )
    .unwrap();
    assert!(available_qualities(&dash_only, BackendKind::Native)
        .unwrap_err()
        .contains("native playback"));
    let mpv = available_qualities(&dash_only, BackendKind::Mpv).unwrap();
    assert_eq!(mpv.len(), 2);
    assert_eq!(mpv[0].label, "Best available");
    assert_eq!(mpv[1].label, "2160p (3840x2160, mp4)");
    assert!(mpv
        .iter()
        .all(|choice| choice.quality != Quality::AudioOnly));
}

#[test]
fn audio_only_is_offered_only_when_audio_exists() {
    let video_only = parse_metadata(
        &json!({"formats": [format("video", Some(720), true, false, "https")]}).to_string(),
    )
    .unwrap();
    let mpv = available_qualities(&video_only, BackendKind::Mpv).unwrap();
    assert!(mpv
        .iter()
        .all(|choice| choice.quality != Quality::AudioOnly));
    assert!(available_qualities(&video_only, BackendKind::Native).is_err());

    let combined = parse_metadata(
        &json!({"formats": [format("combined", Some(720), true, true, "https")]}).to_string(),
    )
    .unwrap();
    for backend in [BackendKind::Native, BackendKind::Mpv] {
        let choices = available_qualities(&combined, backend).unwrap();
        let audio = choice(&choices, Quality::AudioOnly);
        assert_eq!(audio.native_selector().unwrap(), "combined");
        assert_eq!(audio.mpv_selector().unwrap(), "combined");
    }
}

#[test]
fn audio_only_only_links_have_real_audio_choices_and_disable_video() {
    let info = parse_metadata(
        &json!({
            "title": "Direct audio",
            "direct": true,
            "formats": [{
                "format_id": "mpeg",
                "url": "https://media.example.com/audio.mp3",
                "ext": "mp3",
                "vcodec": "none",
                "acodec": "mp3",
                "protocol": "http",
                "filesize_approx": null
            }]
        })
        .to_string(),
    )
    .unwrap();
    assert!(!info.direct_formats_available);
    for backend in [BackendKind::Native, BackendKind::Mpv] {
        let choices = available_qualities(&info, backend).unwrap();
        assert_eq!(choices.len(), 2);
        assert!(choices.iter().all(QualityChoice::is_audio_only));
        let best = choice(&choices, Quality::Best);
        assert_eq!(best.native_selector().unwrap(), "mpeg");
        assert_eq!(best.mpv_selector().unwrap(), "mpeg");
        assert_eq!(mpv_playback_args(best), ["--ytdl-format=mpeg", "--vid=no"]);
        assert_eq!(
            choice(&choices, Quality::AudioOnly)
                .native_selector()
                .unwrap(),
            "mpeg"
        );
    }
    let native = available_qualities(&info, BackendKind::Native).unwrap();
    let stream = parse_resolved_stream("https://media.example.com/audio.mp3", &native[0]).unwrap();
    assert!(stream.audio_only);
    assert_eq!(stream.resolution, "Audio only");

    let dash_audio = parse_metadata(
        &json!({
            "formats": [format("dash-audio", None, false, true, "http_dash_segments")]
        })
        .to_string(),
    )
    .unwrap();
    assert!(available_qualities(&dash_audio, BackendKind::Native).is_err());
    let mpv = available_qualities(&dash_audio, BackendKind::Mpv).unwrap();
    assert_eq!(mpv.len(), 2);
    assert!(mpv.iter().all(QualityChoice::is_audio_only));
    assert!(mpv.iter().all(|choice| choice.native_selector().is_err()));
    assert!(mpv
        .iter()
        .all(|choice| choice.mpv_selector().unwrap() == "dash-audio"));
}

#[test]
fn compatibility_quality_selectors_are_documented_and_bounded() {
    assert_eq!(
        Quality::Best.native_selector(),
        "best[acodec!=none][vcodec!=none]/best"
    );
    assert_eq!(Quality::Best.mpv_selector(), "bv*+ba/b");
    assert_eq!(
        Quality::P1080.native_selector(),
        "best[height<=1080][acodec!=none][vcodec!=none]"
    );
    assert_eq!(
        Quality::P1080.mpv_selector(),
        "bv*[height<=1080]+ba/b[height<=1080]"
    );
    assert_eq!(Quality::AudioOnly.native_selector(), "bestaudio");
    assert_eq!(Quality::AudioOnly.mpv_selector(), "ba");
    assert_eq!(Quality::for_height(1440), Quality::P1440);
    assert_eq!(Quality::for_height(900), Quality::Height(900));
    assert!(Quality::Height(900)
        .native_selector()
        .contains("height<=900"));
}

#[test]
fn mpv_args_use_exact_audio_choice_and_disable_video() {
    let temp = TempDir::new("mpv-args");
    let executable = temp.join("yt-dlp.exe");
    std::fs::write(&executable, b"not executed").unwrap();
    let config = YtdlpConfig {
        cookies_from_browser: Some("firefox".into()),
        extra_args: vec![
            "--socket-timeout=10".into(),
            "--force-ipv4".into(),
            "--format-sort=res".into(),
        ],
        ..config_with_path(executable)
    };
    let info = parse_metadata(&mixed_metadata().to_string()).unwrap();
    let choices = available_qualities(&info, BackendKind::Mpv).unwrap();
    let args = mpv_args(&config, choice(&choices, Quality::AudioOnly)).unwrap();
    assert!(args.contains(&"--ytdl=yes".to_owned()));
    assert!(args.contains(&"--ytdl-format=aac".to_owned()));
    assert!(args.contains(&"--vid=no".to_owned()));
    assert!(args.contains(&"--ytdl-raw-options-append=cookies-from-browser=firefox".to_owned()));
    assert!(args.contains(&"--ytdl-raw-options-append=socket-timeout=10".to_owned()));
    assert!(args.contains(&"--ytdl-raw-options-append=format-sort=res".to_owned()));
    assert!(args.contains(&"--ytdl-raw-options-append=no-playlist=".to_owned()));
    assert!(args.iter().any(|arg| arg.contains("ytdl_hook-ytdl_path=")));
}

#[test]
fn mpv_playback_args_are_exact_and_contain_no_url_or_path() {
    let info = parse_metadata(&mixed_metadata().to_string()).unwrap();
    let choices = available_qualities(&info, BackendKind::Mpv).unwrap();
    assert_eq!(
        mpv_playback_args(choice(&choices, Quality::P2160)),
        ["--ytdl-format=dash2160+aac"]
    );
    let audio = choice(&choices, Quality::AudioOnly);
    assert!(audio.is_audio_only());
    assert_eq!(mpv_playback_args(audio), ["--ytdl-format=aac", "--vid=no"]);
    assert!(!choice(&choices, Quality::P1080).is_audio_only());
}

#[test]
fn selected_format_headers_are_merged_sanitized_and_not_debug_logged() {
    let mut progressive = format("prog720", Some(720), true, true, "https");
    progressive["http_headers"] = json!({
        "user-agent": "  Format Agent  ",
        "Cookie": "session=format-secret",
        "X-Empty": ""
    });
    let mut audio = format("audio", None, false, true, "https");
    audio["http_headers"] = json!({"Cookie": "session=audio-secret"});
    let info = parse_metadata(
        &json!({
            "title": "Header stream",
            "duration": 123.75,
            "http_headers": {
                "Referer": "https://example.com/watch",
                "User-Agent": "Top Level Agent",
                "Origin": "https://example.com"
            },
            "formats": [progressive, audio]
        })
        .to_string(),
    )
    .unwrap();
    assert_eq!(info.http_headers.as_ref().unwrap().len(), 3);
    let choices = available_qualities(&info, BackendKind::Native).unwrap();
    let selected = choice(&choices, Quality::P720);
    let headers = selected.http_headers.as_ref().unwrap();
    assert_eq!(headers.len(), 5);
    assert!(headers.contains(&("Referer".into(), "https://example.com/watch".into())));
    assert!(headers.contains(&("Origin".into(), "https://example.com".into())));
    assert!(headers.contains(&("Cookie".into(), "session=format-secret".into())));
    assert!(headers.contains(&("X-Empty".into(), String::new())));
    assert!(headers
        .iter()
        .any(|(name, value)| name.eq_ignore_ascii_case("user-agent") && value == "Format Agent"));

    let stream = parse_resolved_stream("https://media.example.com/prog720", selected).unwrap();
    assert_eq!(stream.http_headers, selected.http_headers);
    assert_eq!(stream.title, "Header stream");
    assert_eq!(stream.duration, Some(123.75));
    assert_eq!(stream.format_id, "prog720");
    assert_eq!(stream.resolution, "720p");
    let debug = format!("{info:?} {selected:?} {stream:?}");
    assert!(!debug.contains("format-secret"));
    assert!(!debug.contains("audio-secret"));
    assert!(debug.contains("http_headers: Some(5)"));

    let audio = choice(&choices, Quality::AudioOnly);
    let audio_stream = parse_resolved_stream("https://media.example.com/audio", audio).unwrap();
    assert!(audio_stream.audio_only);
    assert_eq!(audio_stream.resolution, "Audio only");
    assert_eq!(audio_stream.format_id, "audio");
    assert!(audio_stream
        .http_headers
        .as_ref()
        .unwrap()
        .contains(&("Cookie".into(), "session=audio-secret".into())));
}

#[test]
fn debug_output_redacts_signed_urls_header_values_and_extra_arg_values() {
    let mut protected = format("protected", Some(720), true, true, "https");
    protected["url"] = json!("https://media.example.com/video?token=url-secret#part");
    protected["http_headers"] = json!({"Authorization": "Bearer header-secret"});
    let info = parse_metadata(
        &json!({
            "webpage_url": "https://example.com/watch?token=webpage-secret",
            "thumbnail": "https://media.example.com/thumb.jpg?token=thumb-secret",
            "http_headers": {"Cookie": "session=cookie-secret"},
            "formats": [protected]
        })
        .to_string(),
    )
    .unwrap();
    let choices = available_qualities(&info, BackendKind::Native).unwrap();
    let selected = choices[0].clone();
    let stream = parse_resolved_stream(
        "https://media.example.com/resolved?token=resolved-secret",
        &selected,
    )
    .unwrap();
    let prompt = QualityPrompt {
        url: "https://example.com/watch?token=prompt-secret".into(),
        title: Some(info.title.clone()),
        duration_secs: info.duration_secs,
        uploader: info.uploader.clone(),
        is_live: info.is_live,
        choices,
    };
    let config = YtdlpConfig {
        extra_args: vec!["--add-header=Authorization: Bearer config-secret".into()],
        ..YtdlpConfig::default()
    };
    let debug = format!("{info:?} {selected:?} {stream:?} {prompt:?} {config:?}");
    for secret in [
        "url-secret",
        "resolved-secret",
        "prompt-secret",
        "webpage-secret",
        "thumb-secret",
        "header-secret",
        "cookie-secret",
        "config-secret",
    ] {
        assert!(!debug.contains(secret), "debug leaked {secret}: {debug}");
    }
    assert!(debug.contains("<redacted>"));
    assert!(debug.contains("extra_args: 1"));
}

#[test]
fn header_names_are_case_insensitive_and_valid_token_punctuation_is_preserved() {
    let info = parse_metadata(
        &json!({
            "http_headers": {
                "User-Agent": "first",
                "user-agent": "second",
                "X|Token": "a|b",
                "X-Empty": ""
            },
            "formats": [format("prog", Some(720), true, true, "https")]
        })
        .to_string(),
    )
    .unwrap();
    let headers = info.http_headers.unwrap();
    assert_eq!(headers.len(), 3);
    assert_eq!(
        headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("user-agent"))
            .count(),
        1
    );
    assert!(headers.contains(&("user-agent".into(), "second".into())));
    assert!(headers.contains(&("X|Token".into(), "a|b".into())));
    assert!(headers.contains(&("X-Empty".into(), String::new())));
}

#[test]
fn invalid_or_oversized_headers_are_rejected_without_echoing_secrets() {
    for headers in [
        json!({"": "secret"}),
        json!({"Bad Name": "secret"}),
        json!({"Bad:Name": "secret"}),
        json!({"X-é": "secret"}),
        json!({"X-Test": "secret\u{85}"}),
        json!({"X-Test": "secret\r\nInjected: yes"}),
        json!({"X-Test": "secret\n"}),
        json!({"X-Test": "secret\0"}),
        json!({"X-Test": 7}),
        json!({"X".repeat(129): "secret"}),
        json!({"X-Test": "x".repeat(4097)}),
    ] {
        let error = parse_metadata(&json!({"http_headers": headers}).to_string()).unwrap_err();
        assert!(error.contains("invalid HTTP headers"));
        assert!(!error.contains("secret"));
        assert!(!error.contains("Injected"));
    }

    let mut too_many = serde_json::Map::new();
    for index in 0..33 {
        too_many.insert(format!("X-Header-{index}"), json!("value"));
    }
    assert!(parse_metadata(&json!({"http_headers": too_many}).to_string()).is_err());

    let mut too_large = serde_json::Map::new();
    for index in 0..16 {
        too_large.insert(format!("X-Header-{index}"), json!("x".repeat(4096)));
    }
    assert!(parse_metadata(&json!({"http_headers": too_large}).to_string()).is_err());

    let mut bad_format = format("bad-headers", Some(720), true, true, "https");
    bad_format["http_headers"] = json!({"Cookie": "format-secret\r\n"});
    let error = parse_metadata(&json!({"formats": [bad_format]}).to_string()).unwrap_err();
    assert!(error.contains("invalid HTTP headers"));
    assert!(!error.contains("format-secret"));
}

#[test]
fn stream_parser_accepts_one_url_and_rejects_multiple_or_local_urls() {
    let info = parse_metadata(
        &json!({
            "title": "Stream title",
            "duration": 91.5,
            "formats": [format("prog720", Some(720), true, true, "https")]
        })
        .to_string(),
    )
    .unwrap();
    let choices = available_qualities(&info, BackendKind::Native).unwrap();
    let selected = choice(&choices, Quality::P720);
    let stream = parse_resolved_stream(
        " \r\nhttps://media.example.com/video.mp4?token=a&b=c \r\n",
        selected,
    )
    .unwrap();
    assert_eq!(
        stream.url,
        "https://media.example.com/video.mp4?token=a&b=c"
    );
    assert_eq!(stream.http_headers, None);
    assert!(!stream.audio_only);
    assert_eq!(stream.title, "Stream title");
    assert_eq!(stream.duration, Some(91.5));
    assert_eq!(stream.format_id, "prog720");
    assert_eq!(stream.height, Some(720));
    assert_eq!(stream.resolution, "720p");

    let error = parse_resolved_stream(
        "https://media.example.com/video.mp4\nhttps://media.example.com/audio.m4a\n",
        selected,
    )
    .unwrap_err();
    assert!(error.contains("multiple URLs"));
    assert!(error.contains("mpv"));
    assert!(error.contains("never concatenated"));
    assert!(parse_resolved_stream(" \n", selected)
        .unwrap_err()
        .contains("no stream URL"));
    assert!(parse_resolved_stream("file:///tmp/video.mp4", selected).is_err());
    assert!(parse_resolved_stream("https://media.example.com/a b", selected).is_err());
}

#[test]
fn extra_args_and_cookies_are_sanitized() {
    let valid = YtdlpConfig {
        cookies_from_browser: Some(" chrome ".into()),
        extra_args: vec![
            "--socket-timeout=10".into(),
            "--add-header=Referer: https://example.com".into(),
            "--force-ipv4".into(),
            "--format-sort=res".into(),
        ],
        ..YtdlpConfig::default()
    };
    valid.validate().unwrap();

    for args in [
        vec!["https://example.com/other".into()],
        vec!["-f=best".into()],
        vec!["---socket-timeout=10".into()],
        vec!["--bad_option=value".into()],
        vec!["--format=best".into()],
        vec!["--format".into()],
        vec!["--".into()],
        vec!["--option=line\nbreak".into()],
        vec!["--option=nul\0byte".into()],
        vec![" --option=value".into()],
        vec!["--option=value ".into()],
        vec!["-".into()],
        vec![format!("--option={}", "x".repeat(512))],
        vec!["--option=value".into(); 17],
    ] {
        let config = YtdlpConfig {
            extra_args: args,
            ..YtdlpConfig::default()
        };
        assert!(config.validate().is_err(), "should reject {config:?}");
    }
    for path in [
        " yt-dlp.exe",
        "yt-dlp.exe ",
        "yt-dlp\n.exe",
        "yt-dlp|evil.exe",
    ] {
        let config = YtdlpConfig {
            path: path.into(),
            ..YtdlpConfig::default()
        };
        assert!(config.validate().is_err(), "should reject {path:?}");
    }
    for browser in [
        "",
        "chrome profile",
        "../chrome",
        "chrome\nfirefox",
        "chrome\n",
        "\tchrome",
        "chrome|firefox",
        &"x".repeat(65),
    ] {
        let config = YtdlpConfig {
            cookies_from_browser: Some(browser.into()),
            ..YtdlpConfig::default()
        };
        assert!(config.validate().is_err(), "should reject {browser:?}");
    }
}

#[test]
fn mpv_rejects_list_delimiters_in_paths_and_extra_args() {
    let temp = TempDir::new("mpv-args-delimiters");
    let executable = temp.join("yt-dlp.exe");
    std::fs::write(&executable, b"not executed").unwrap();
    let info = parse_metadata(
        &json!({"formats": [format("prog", Some(720), true, true, "https")]}).to_string(),
    )
    .unwrap();
    let choices = available_qualities(&info, BackendKind::Mpv).unwrap();
    for value in ["a,b", "a;b", "a[b", "a]b", "a|b"] {
        let config = YtdlpConfig {
            extra_args: vec![format!("--add-header=X-Test: {value}")],
            ..config_with_path(executable.clone())
        };
        config.validate().unwrap();
        let error = mpv_args(&config, &choices[0]).unwrap_err();
        assert!(error.contains("mpv list delimiters"), "{error}");
    }

    let comma_path = TempDir::new("mpv,path");
    let executable = comma_path.join("yt-dlp.exe");
    std::fs::write(&executable, b"not executed").unwrap();
    let error = mpv_args(&config_with_path(executable), &choices[0]).unwrap_err();
    assert!(
        error.contains("path contains mpv list delimiters"),
        "{error}"
    );
}

#[test]
fn missing_binary_and_disabled_errors_are_actionable_without_network() {
    let temp = TempDir::new("missing");
    let config = config_with_path(temp.join("does-not-exist.exe"));
    let error = fetch_metadata(URL, &config).unwrap_err();
    assert!(error.contains("winget install yt-dlp"));
    assert!(error.contains("NOVA_YTDLP"));
    assert!(error.contains("Settings"));

    let disabled = YtdlpConfig {
        enabled: false,
        ..config
    };
    assert!(disabled
        .resolve_executable()
        .unwrap_err()
        .contains("disabled"));
    if let Some(path) = find_ytdlp() {
        assert!(path.is_file());
    }
}

#[test]
fn shell_script_override_is_rejected() {
    let temp = TempDir::new("shell-script");
    let script = temp.join("yt-dlp.cmd");
    std::fs::write(&script, b"echo not allowed").unwrap();
    assert!(config_with_path(script)
        .resolve_executable()
        .unwrap_err()
        .contains("not a .bat/.cmd"));
}

#[test]
fn cancellation_and_auto_backend_fail_before_starting_a_process() {
    let cancel = CancelToken::new();
    let clone = cancel.clone();
    clone.cancel();
    assert!(cancel.is_cancelled());
    let error =
        prepare_url_prompt(URL, &YtdlpConfig::default(), BackendKind::Native, &cancel).unwrap_err();
    assert_eq!(error, "yt-dlp operation cancelled");

    let error = prepare_url_prompt(
        URL,
        &YtdlpConfig::default(),
        BackendKind::Auto,
        &CancelToken::new(),
    )
    .unwrap_err();
    assert!(error.contains("resolve the Auto backend"));
}

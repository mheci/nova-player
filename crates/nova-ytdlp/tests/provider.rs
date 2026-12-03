//! Process-level tests against a deterministic mock yt-dlp binary.
//!
//! No public network is used. Each URL selects a JSON fixture under
//! `tests/fixtures`; the mock also records its argv for security assertions.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use nova_ytdlp::{
    CookieSource, FormatSelection, Headers, ProxyUrl, Ytdlp, YtdlpError, YtdlpOptions,
};

fn client(options: YtdlpOptions) -> Ytdlp {
    Ytdlp::new(env!("CARGO_BIN_EXE_mock_ytdlp"), options).expect("mock executable")
}

fn url(case: &str) -> String {
    format!("https://fixture.test/{case}?run={}", std::process::id())
}

fn args_path(case: &str) -> PathBuf {
    std::env::temp_dir()
        .join("nova-ytdlp-mock")
        .join(std::process::id().to_string())
        .join(format!("{case}.args"))
}

#[test]
fn probe_reads_mock_metadata_and_validates_formats() {
    let info = client(YtdlpOptions::default())
        .probe(&url("basic"), &nova_ytdlp::CancelToken::new())
        .unwrap();
    assert_eq!(info.title, "Example Video Title");
    assert_eq!(info.duration_secs, Some(125.5));
    assert_eq!(info.formats.len(), 4);
    assert_eq!(info.playable_formats().count(), 3);
    assert_eq!(
        info.formats[0].headers().get("Cookie"),
        Some("session=SECRET")
    );
}

#[test]
fn resolve_returns_video_and_audio_tracks_for_split_formats() {
    let stream = client(YtdlpOptions::default())
        .resolve(
            &url("dash"),
            FormatSelection::Best,
            &nova_ytdlp::CancelToken::new(),
        )
        .unwrap();
    assert_eq!(stream.tracks.len(), 2);
    assert_eq!(stream.tracks[0].kind, nova_ytdlp::TrackKind::Video);
    assert_eq!(stream.tracks[0].format_id, "137");
    assert_eq!(stream.tracks[1].kind, nova_ytdlp::TrackKind::Audio);
    assert_eq!(stream.tracks[1].format_id, "140");
    assert!(stream.tracks[1].url().as_str().contains("SECRET140"));
}

#[test]
fn resolve_honors_max_height_and_propagates_headers() {
    let stream = client(YtdlpOptions::default())
        .resolve(
            &url("basic"),
            FormatSelection::MaxHeight(720),
            &nova_ytdlp::CancelToken::new(),
        )
        .unwrap();
    assert_eq!(stream.tracks.len(), 1);
    assert_eq!(stream.tracks[0].format_id, "18");
    assert_eq!(
        stream.tracks[0].headers().get("Cookie"),
        Some("session=SECRET")
    );
    assert_eq!(
        stream.tracks[0].headers().get("User-Agent"),
        Some("FormatAgent/1.0")
    );
}

#[test]
fn cookies_headers_proxy_and_safety_flags_reach_the_child() {
    let cookie_path =
        std::env::temp_dir().join(format!("nova-ytdlp-cookie-{}.txt", std::process::id()));
    fs::write(&cookie_path, "# Netscape HTTP Cookie File\n").unwrap();
    let options = YtdlpOptions {
        cookies: CookieSource::File(cookie_path.clone()),
        proxy: Some(ProxyUrl::parse("http://user:pass@127.0.0.1:8080").unwrap()),
        request_headers: Headers::from_pairs([("Authorization", "Bearer SECRET")]).unwrap(),
        extractor_args: vec!["youtube:player_client=tv".into()],
        socket_timeout: Some(Duration::from_secs(30)),
        ..YtdlpOptions::default()
    };
    let debug = format!("{options:?}");
    assert!(!debug.contains("pass"));
    assert!(!debug.contains("SECRET"));
    assert!(!debug.contains("nova-ytdlp-cookie"));

    client(options)
        .probe(&url("audio"), &nova_ytdlp::CancelToken::new())
        .unwrap();

    let args = fs::read_to_string(args_path("audio")).unwrap();
    let args: Vec<&str> = args.lines().collect();
    assert_eq!(args[0], "--ignore-config");
    assert!(args.contains(&"--no-warnings"));
    assert!(args.contains(&"--no-playlist"));
    assert!(args.contains(&"--no-progress"));
    assert!(args.contains(&"--proxy=http://user:pass@127.0.0.1:8080"));
    assert!(args.contains(&"--add-header=Authorization: Bearer SECRET"));
    assert!(args.contains(&"--extractor-args=youtube:player_client=tv"));
    assert!(args.contains(&"--socket-timeout=30"));
    assert!(args.contains(&"-J"));
    let cookie_index = args.iter().position(|arg| *arg == "--cookies").unwrap();
    assert_eq!(args[cookie_index + 1], cookie_path.to_string_lossy());
    assert_eq!(&args[args.len() - 2..], ["--", &url("audio")]);
    let _ = fs::remove_file(cookie_path);
}

#[test]
fn error_output_is_redacted() {
    let error = client(YtdlpOptions::default())
        .probe(&url("error"), &nova_ytdlp::CancelToken::new())
        .unwrap_err();
    let YtdlpError::Exit { code, detail } = error else {
        panic!("expected exit error, got {error:?}");
    };
    assert_eq!(code, Some(1));
    assert!(!detail.contains("SECRET"));
    assert!(!detail.contains("pass"));
    assert!(!detail.contains("/private"));
    assert!(detail.contains("fixture.test"));
}

#[test]
fn playlist_private_upcoming_and_bad_json_are_rejected() {
    for (case, expected) in [
        ("playlist", "playlist"),
        ("private", "private"),
        ("upcoming", "upcoming"),
        ("badjson", "json"),
    ] {
        let error = client(YtdlpOptions::default())
            .probe(&url(case), &nova_ytdlp::CancelToken::new())
            .unwrap_err();
        match (case, error) {
            ("playlist", YtdlpError::PlaylistUnsupported) => {}
            ("private", YtdlpError::Unavailable) => {}
            ("upcoming", YtdlpError::Upcoming) => {}
            ("badjson", YtdlpError::InvalidJson) => {}
            (_, error) => panic!("unexpected error for {expected}: {error:?}"),
        }
    }
}

#[test]
fn version_is_read_without_a_url() {
    let version = client(YtdlpOptions::default())
        .version(&nova_ytdlp::CancelToken::new())
        .unwrap();
    assert_eq!(version, "2026.01.01");
}

#[test]
fn timeout_kills_the_mock_process() {
    let options = YtdlpOptions {
        timeout: Duration::from_millis(150),
        ..YtdlpOptions::default()
    };
    let started = Instant::now();
    let error = client(options)
        .probe(&url("sleep"), &nova_ytdlp::CancelToken::new())
        .unwrap_err();
    assert!(matches!(error, YtdlpError::Timeout), "{error:?}");
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn cancellation_stops_the_mock_process() {
    let client = Arc::new(client(YtdlpOptions::default()));
    let cancel = nova_ytdlp::CancelToken::new();
    let child_cancel = cancel.clone();
    let target = url("sleep");
    let handle = thread::spawn(move || client.probe(&target, &child_cancel));
    thread::sleep(Duration::from_millis(100));
    cancel.cancel();
    let error = handle.join().unwrap().unwrap_err();
    assert!(error.is_cancelled(), "{error:?}");
}

#[test]
fn missing_executable_is_a_typed_error() {
    let path = std::env::temp_dir().join(format!("nova-ytdlp-missing-{}.exe", std::process::id()));
    let error = Ytdlp::new(path, YtdlpOptions::default()).unwrap_err();
    assert!(matches!(error, YtdlpError::ProgramNotFound));
}

#[test]
fn non_zero_exit_is_reported_without_url_leakage() {
    let error = client(YtdlpOptions::default())
        .probe(&url("exit7"), &nova_ytdlp::CancelToken::new())
        .unwrap_err();
    let YtdlpError::Exit { code, detail } = error else {
        panic!("expected exit error, got {error:?}");
    };
    assert_eq!(code, Some(7));
    assert!(detail.contains("plain failure"));
}

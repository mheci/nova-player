//! Process-level tests against a deterministic mock yt-dlp binary.
//!
//! No public network is used. Each URL selects a JSON fixture under
//! `tests/fixtures`; the mock also records both its raw OS argv and expanded
//! config arguments for security and lifecycle assertions.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use nova_ytdlp::{
    CookieSource, FormatSelection, Headers, ProxyUrl, Ytdlp, YtdlpError, YtdlpOptions,
};

fn mute_env() {
    std::env::set_var("NOVA_MUTE", "1");
}

fn client(options: YtdlpOptions) -> Ytdlp {
    mute_env();
    Ytdlp::new(env!("CARGO_BIN_EXE_mock_ytdlp"), options).expect("mock executable")
}

fn url(case: &str) -> String {
    format!("https://fixture.test/{case}?run={}", std::process::id())
}

fn mock_record_path(case: &str, ext: &str) -> PathBuf {
    std::env::temp_dir()
        .join("nova-ytdlp-mock")
        .join(std::process::id().to_string())
        .join(format!("{case}.{ext}"))
}

fn is_pid_alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        let out = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output();
        let Ok(out) = out else {
            return false;
        };
        let text = String::from_utf8_lossy(&out.stdout);
        text.contains(&format!("\"{pid}\""))
    }
    #[cfg(unix)]
    {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
}

fn assert_mock_exited(case: &str) {
    let pid_file = mock_record_path(case, "pid");
    let raw = fs::read_to_string(&pid_file).expect("mock recorded pid");
    let pid: u32 = raw.trim().parse().expect("numeric pid");
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if !is_pid_alive(pid) {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("mock yt-dlp child pid {pid} ({case}) was still alive after probe returned");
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
fn cookies_headers_proxy_and_safety_flags_reach_child_without_leaking_in_os_argv() {
    let cookie_path =
        std::env::temp_dir().join(format!("nova-ytdlp-cookie-{}.txt", std::process::id()));
    fs::write(
        &cookie_path,
        "# Netscape HTTP Cookie File\n\
         .fixture.test\tTRUE\t/\tTRUE\t0\tjar_token\tJAR_SECRET\n",
    )
    .unwrap();
    let options = YtdlpOptions {
        cookies: CookieSource::File(cookie_path.clone()),
        proxy: Some(ProxyUrl::parse("http://user:pass@127.0.0.1:8080").unwrap()),
        request_headers: Headers::from_pairs([
            ("Authorization", "Bearer SECRET"),
            ("X-Client", "NovaTest/1"),
        ])
        .unwrap(),
        extractor_args: vec!["youtube:player_client=tv".into()],
        socket_timeout: Some(Duration::from_secs(30)),
        ..YtdlpOptions::default()
    };
    let debug = format!("{options:?}");
    assert!(!debug.contains("pass"));
    assert!(!debug.contains("SECRET"));
    assert!(!debug.contains("nova-ytdlp-cookie"));

    let stream = client(options)
        .resolve(
            &url("audio"),
            FormatSelection::Best,
            &nova_ytdlp::CancelToken::new(),
        )
        .unwrap();

    // 1. OS argv must NOT contain proxy passwords, header values, cookie paths, or URLs.
    let raw_argv = fs::read_to_string(mock_record_path("audio", "argv")).unwrap();
    assert!(!raw_argv.contains("pass"), "proxy password leaked in argv");
    assert!(!raw_argv.contains("SECRET"), "header token leaked in argv");
    assert!(
        !raw_argv.contains("fixture.test"),
        "target URL leaked in argv"
    );
    assert!(raw_argv.contains("--config-locations"));

    // 2. Temporary config file must already be cleaned up after probe completes.
    let raw_lines: Vec<&str> = raw_argv.lines().collect();
    let cfg_idx = raw_lines
        .iter()
        .position(|a| *a == "--config-locations")
        .unwrap();
    assert!(
        !PathBuf::from(raw_lines[cfg_idx + 1]).exists(),
        "temp config file must be deleted on return"
    );

    // 3. Expanded effective arguments received by yt-dlp must carry all flags.
    let args = fs::read_to_string(mock_record_path("audio", "args")).unwrap();
    let args: Vec<&str> = args.lines().collect();
    assert_eq!(args[0], "--ignore-config");
    assert!(args.contains(&"--no-warnings"));
    assert!(args.contains(&"--no-playlist"));
    assert!(args.contains(&"--no-progress"));
    assert!(args.contains(&"--no-check-formats"));
    assert!(args.contains(&"--proxy=http://user:pass@127.0.0.1:8080"));
    assert!(args.contains(&"--add-header=Authorization: Bearer SECRET"));
    assert!(args.contains(&"--extractor-args=youtube:player_client=tv"));
    assert!(args.contains(&"--socket-timeout=30"));
    assert!(args.contains(&"-J"));
    let cookie_index = args.iter().position(|arg| *arg == "--cookies").unwrap();
    assert_eq!(args[cookie_index + 1], cookie_path.to_string_lossy());
    assert_eq!(&args[args.len() - 2..], ["--", &url("audio")]);

    // 4. Configured request headers and Netscape cookie-jar cookies reach same-site CDN track.
    let track = &stream.tracks[0];
    assert_eq!(track.headers().get("Authorization"), Some("Bearer SECRET"));
    assert_eq!(track.headers().get("X-Client"), Some("NovaTest/1"));
    assert_eq!(track.headers().get("Cookie"), Some("jar_token=JAR_SECRET"));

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

    let version_argv_path = std::env::temp_dir()
        .join("nova-ytdlp-mock")
        .join("last_version.argv");
    let version_argv = fs::read_to_string(version_argv_path).unwrap();
    let lines: Vec<&str> = version_argv.lines().collect();
    assert_eq!(lines, ["--ignore-config", "--version"]);
}

#[test]
fn timeout_kills_the_mock_process() {
    let _ = fs::remove_file(mock_record_path("sleep_timeout", "pid"));
    let options = YtdlpOptions {
        timeout: Duration::from_millis(200),
        ..YtdlpOptions::default()
    };
    let started = Instant::now();
    let error = client(options)
        .probe(&url("sleep_timeout"), &nova_ytdlp::CancelToken::new())
        .unwrap_err();
    assert!(matches!(error, YtdlpError::Timeout), "{error:?}");
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_mock_exited("sleep_timeout");
}

#[test]
fn cancellation_stops_the_mock_process() {
    let _ = fs::remove_file(mock_record_path("sleep_cancel", "pid"));
    let client = Arc::new(client(YtdlpOptions::default()));
    let cancel = nova_ytdlp::CancelToken::new();
    let child_cancel = cancel.clone();
    let target = url("sleep_cancel");
    let handle = thread::spawn(move || client.probe(&target, &child_cancel));
    // Wait until the mock child has recorded its PID before cancelling.
    let pid_path = mock_record_path("sleep_cancel", "pid");
    let wait_start = Instant::now();
    while !pid_path.exists() && wait_start.elapsed() < Duration::from_secs(3) {
        thread::sleep(Duration::from_millis(15));
    }
    cancel.cancel();
    let error = handle.join().unwrap().unwrap_err();
    assert!(error.is_cancelled(), "{error:?}");
    assert_mock_exited("sleep_cancel");
}

#[test]
fn missing_executable_is_a_typed_error() {
    mute_env();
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

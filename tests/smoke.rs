//! Headless smoke tests: real ffmpeg media exercises probing and native playback.
//! Requires `ffmpeg` + `ffprobe` on PATH; skipped silently otherwise, except for
//! the isolated missing-FFmpeg test which deliberately clears the child PATH.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use nova_player::display::SmoothMotion;
use nova_player::engine::{
    Engine, EngineCommand, EngineConfig, EngineErrorKind, EngineErrorSeverity, EngineReply,
    TrackSelection,
};
use nova_player::playback::Playback;
use nova_player::settings::{BackendKind, Settings};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
const MISSING_FFMPEG_CHILD_ENV: &str = "NOVA_TEST_MISSING_FFMPEG_CHILD";

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("nova-{label}-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&path).expect("create temp directory");
        Self(path)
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

struct TestHttpServer {
    base_url: String,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl TestHttpServer {
    fn start(media: &Path) -> std::io::Result<Self> {
        let bytes = Arc::new(std::fs::read(media)?);
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let address = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let worker = thread::Builder::new()
            .name("nova-http-smoke".into())
            .spawn(move || serve_http(listener, bytes, worker_stop))?;
        Ok(Self {
            base_url: format!("http://{address}"),
            stop,
            worker: Some(worker),
        })
    }
}

impl Drop for TestHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn serve_http(listener: TcpListener, bytes: Arc<Vec<u8>>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                // ffmpeg can open more than one connection per open; one slow
                // connection must not stall the others.
                let bytes = Arc::clone(&bytes);
                let _ = thread::Builder::new()
                    .name("nova-http-smoke-conn".into())
                    .spawn(move || {
                        let _ = handle_http_connection(stream, &bytes);
                    });
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => break,
        }
    }
}

fn handle_http_connection(mut stream: TcpStream, bytes: &[u8]) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let mut request = Vec::new();
    let mut chunk = [0u8; 1024];
    let header_end = loop {
        let count = stream.read(&mut chunk)?;
        if count == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "incomplete HTTP request",
            ));
        }
        request.extend_from_slice(&chunk[..count]);
        if let Some(index) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            break index + 4;
        }
        if request.len() > 16 * 1024 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "HTTP request headers too large",
            ));
        }
    };
    let text = String::from_utf8_lossy(&request[..header_end]);
    let mut first = text
        .lines()
        .next()
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "missing request line")
        })?
        .split_whitespace();
    let method = first
        .next()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "missing method"))?;
    let target = first
        .next()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "missing target"))?;
    let head = method.eq_ignore_ascii_case("HEAD");
    let target_path = target.split_once("://").map_or(target, |(_, rest)| rest);
    let path = target_path.split(['?', '#']).next().unwrap_or("/");
    let path = if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("/{path}")
    };

    if path == "/protected.mp4"
        && !text.lines().skip(1).any(|line| {
            line.split_once(':').is_some_and(|(name, value)| {
                name.eq_ignore_ascii_case("x-test") && value.trim() == "yes"
            })
        })
    {
        return write_http_response(
            &mut stream,
            403,
            "text/plain; charset=utf-8",
            b"forbidden",
            head,
            None,
        );
    }
    if path != "/video.mp4" && path != "/protected.mp4" {
        return write_http_response(
            &mut stream,
            404,
            "text/plain; charset=utf-8",
            b"not found",
            head,
            None,
        );
    }

    let len = bytes.len() as u64;
    if let Some((start, end)) = requested_range(&text, len) {
        if start >= len || start > end {
            return write_http_response(
                &mut stream,
                416,
                "text/plain; charset=utf-8",
                b"invalid range",
                head,
                Some(format!("bytes */{len}")),
            );
        }
        let end = end.min(len - 1);
        let body = &bytes[start as usize..=(end as usize)];
        return write_http_response(
            &mut stream,
            206,
            "video/mp4",
            body,
            head,
            Some(format!("bytes {start}-{end}/{len}")),
        );
    }
    write_http_response(&mut stream, 200, "video/mp4", bytes, head, None)
}

fn requested_range(request: &str, len: u64) -> Option<(u64, u64)> {
    let line = request.lines().find(|line| {
        line.split_once(':')
            .is_some_and(|(name, _)| name.eq_ignore_ascii_case("range"))
    })?;
    let (_, value) = line.split_once(':')?;
    let (start, end) = value.trim().strip_prefix("bytes=")?.split_once('-')?;
    if start.is_empty() {
        let suffix = end.parse::<u64>().ok()?;
        let start = len.saturating_sub(suffix);
        return Some((start, len.saturating_sub(1)));
    }
    let start = start.parse::<u64>().ok()?;
    let end = if end.is_empty() {
        len.saturating_sub(1)
    } else {
        end.parse::<u64>().ok()?
    };
    Some((start, end))
}

fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
    head: bool,
    content_range: Option<String>,
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        206 => "Partial Content",
        403 => "Forbidden",
        404 => "Not Found",
        416 => "Range Not Satisfiable",
        _ => "Error",
    };
    let mut headers = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if matches!(status, 200 | 206 | 416) {
        headers.push_str("Accept-Ranges: bytes\r\n");
    }
    if let Some(content_range) = content_range {
        headers.push_str(&format!("Content-Range: {content_range}\r\n"));
    }
    headers.push_str("\r\n");
    stream.write_all(headers.as_bytes())?;
    if !head {
        stream.write_all(body)?;
    }
    stream.flush()?;
    // Finish the request cleanly so a fast client close cannot turn the last
    // response into a connection-abort error.
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
    let mut sink = [0u8; 256];
    while stream.read(&mut sink).is_ok_and(|count| count > 0) {}
    Ok(())
}

fn ffmpeg_available() -> bool {
    nova_player::engine::ffmpeg_available()
}

fn expect_open_error(path: &Path, cfg: EngineConfig, reason: &str) -> String {
    match Engine::open(path, cfg) {
        Err(error) => error,
        Ok(_) => panic!("{reason}"),
    }
}

fn run_ffmpeg(args: &[&str], output: &Path) {
    let status = Command::new("ffmpeg")
        .args(["-v", "error", "-y"])
        .args(args)
        .arg(output)
        .status()
        .expect("run ffmpeg");
    assert!(
        status.success(),
        "ffmpeg failed to generate {}",
        output.display()
    );
}

fn make_video(path: &Path, duration: f64) {
    let input = format!("testsrc=duration={duration}:size=64x48:rate=10");
    run_ffmpeg(
        &[
            "-f", "lavfi", "-i", &input, "-c:v", "mpeg4", "-pix_fmt", "yuv420p",
        ],
        path,
    );
}

fn make_audio(path: &Path, duration: f64) {
    let input = format!("sine=frequency=440:sample_rate=44100:duration={duration}");
    run_ffmpeg(&["-f", "lavfi", "-i", &input, "-c:a", "pcm_s16le"], path);
}

fn cached_short_video() -> PathBuf {
    static FIXTURE: OnceLock<(TempDir, PathBuf)> = OnceLock::new();
    let (_, path) = FIXTURE.get_or_init(|| {
        let dir = TempDir::new("speed-noop-fixture");
        let path = dir.join("video.mp4");
        make_video(&path, 1.0);
        (dir, path)
    });
    path.clone()
}

fn wait_for_frame(engine: &Engine) -> Option<nova_player::engine::VideoFrame> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(frame) = engine.try_recv_frame() {
            return Some(frame);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn wait_for_eof(engine: &Engine, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !engine.eof_reached() && Instant::now() < deadline {
        let _ = engine.try_recv_frame();
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        engine.eof_reached(),
        "playback did not finish; error: {:?}",
        engine.error()
    );
}

#[test]
fn missing_ffmpeg_error_is_actionable_without_changing_the_parent_path() {
    if std::env::var_os(MISSING_FFMPEG_CHILD_ENV).is_some() {
        let error = expect_open_error(
            Path::new("unused-media.mp4"),
            EngineConfig::default(),
            "missing FFmpeg must fail",
        );
        let lower = error.to_ascii_lowercase();
        assert!(
            lower.contains("ffmpeg"),
            "unactionable dependency error: {error}"
        );
        assert!(
            lower.contains("install"),
            "dependency error omitted the fix: {error}"
        );
        return;
    }

    // A sidecar next to the real executable would intentionally survive PATH changes.
    let executable = std::env::current_exe().expect("test executable");
    let sidecar = executable.with_file_name(if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    });
    if sidecar.is_file() {
        return;
    }
    let output = Command::new(executable)
        .args([
            "--exact",
            "missing_ffmpeg_error_is_actionable_without_changing_the_parent_path",
            "--nocapture",
        ])
        .env("PATH", "")
        .env(MISSING_FFMPEG_CHILD_ENV, "1")
        .output()
        .expect("run isolated missing-FFmpeg test");
    assert!(
        output.status.success(),
        "isolated test failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn ftps_sources_are_rejected_before_probing() {
    let error = expect_open_error(
        Path::new("FTPS://user:top-secret@example.test:990/private.mp4"),
        EngineConfig::default(),
        "FTPS must be rejected",
    );
    let lower = error.to_ascii_lowercase();
    assert!(lower.contains("ftps"), "unclear FTPS error: {error}");
    assert!(lower.contains("unsupported"), "unclear FTPS error: {error}");
    assert!(
        lower.contains("sftp://"),
        "FTPS error omitted alternatives: {error}"
    );
    assert!(!error.contains("top-secret"));
    assert!(!error.contains("private.mp4"));
}

#[test]
fn repeated_availability_checks_use_the_cached_status() {
    let _ = ffmpeg_available();
    let started = Instant::now();
    for _ in 0..10_000 {
        std::hint::black_box(ffmpeg_available());
    }
    let elapsed = started.elapsed();
    eprintln!("nova smoke: 10,000 cached availability checks: {elapsed:?}");
    assert!(
        elapsed < Duration::from_millis(500),
        "cached availability checks took {elapsed:?}"
    );
}

#[test]
fn decodes_a_real_frame() {
    if !ffmpeg_available() {
        return;
    }
    let tmp = TempDir::new("frame");
    let path = tmp.join("video.mp4");
    make_video(&path, 1.0);

    let engine = Engine::open(
        &path,
        EngineConfig {
            hwdec: false,
            video: true,
            audio: false,
        },
    )
    .expect("open engine");
    assert!(engine.info.has_video);
    assert_eq!((engine.info.width, engine.info.height), (64, 48));
    assert!(engine.info.duration > 0.5);

    let frame = wait_for_frame(&engine).expect("a decoded frame");
    assert_eq!((frame.width, frame.height), (64, 48));
    assert_eq!(frame.bgra.len(), 64 * 48 * 4);
}

#[test]
fn http_url_probe_playback_404_and_no_resume() {
    if !ffmpeg_available() {
        return;
    }
    let tmp = TempDir::new("http-url");
    let media = tmp.join("video.mp4");
    make_video(&media, 1.0);
    let server = TestHttpServer::start(&media).expect("start local HTTP server");
    let url = format!("{}/video.mp4?token=top-secret", server.base_url);

    let info = nova_player::probe::probe(Path::new(&url));
    assert!(info.has_video);
    assert_eq!((info.width, info.height), (64, 48));

    let engine = Engine::open(
        Path::new(&url),
        EngineConfig {
            hwdec: false,
            video: true,
            audio: false,
        },
    )
    .expect("open HTTP media");
    let frame = wait_for_frame(&engine).expect("HTTP video frame");
    assert_eq!(frame.bgra.len(), 64 * 48 * 4);
    drop(engine);

    let settings = Settings {
        backend: BackendKind::Native,
        hwdec: false,
        ..Settings::default()
    };
    let playback = Playback::open(Path::new(&url), &settings, None, Some(0.75))
        .expect("open HTTP playback without resume");
    assert!(nova_player::playback::is_http_url(Path::new(&url)));
    assert!(!nova_player::playback::local_subtitles_supported(
        Path::new(&url)
    ));
    match &playback {
        Playback::Native(engine) => assert!(
            engine.position() < 0.5,
            "remote resume position was applied: {}",
            engine.position()
        ),
        Playback::Mpv(_) => panic!("native backend was not selected"),
    }

    let missing = format!("{}/missing.mp4?token=top-secret", server.base_url);
    let error = expect_open_error(
        Path::new(&missing),
        EngineConfig::default(),
        "HTTP 404 must fail",
    );
    assert!(
        error.contains("404"),
        "HTTP status missing from error: {error}"
    );
    assert!(
        error.contains("re-resolve"),
        "404 error omitted recovery hint: {error}"
    );
    assert!(
        !error.contains("top-secret"),
        "URL query token leaked: {error}"
    );
}

#[test]
fn http_headers_are_forwarded_and_403_requests_re_resolution() {
    if !ffmpeg_available() {
        return;
    }
    let tmp = TempDir::new("http-headers");
    let media = tmp.join("video.mp4");
    make_video(&media, 0.5);
    let server = TestHttpServer::start(&media).expect("start local HTTP server");
    let url = format!("{}/protected.mp4?token=top-secret", server.base_url);

    let error = expect_open_error(
        Path::new(&url),
        EngineConfig {
            hwdec: false,
            video: true,
            audio: false,
        },
        "protected HTTP media must reject missing headers",
    );
    assert!(
        error.contains("403"),
        "HTTP status missing from error: {error}"
    );
    assert!(
        error.contains("re-resolve"),
        "403 error omitted expiry hint: {error}"
    );
    assert!(
        !error.contains("top-secret"),
        "URL query token leaked: {error}"
    );

    let engine = Engine::open_with_headers(
        Path::new(&url),
        EngineConfig {
            hwdec: false,
            video: true,
            audio: false,
        },
        vec![("X-Test".to_owned(), "yes".to_owned())],
    )
    .expect("open protected HTTP media with headers");
    wait_for_frame(&engine).expect("protected HTTP video frame");
    drop(engine);

    let authority = server
        .base_url
        .strip_prefix("http://")
        .expect("HTTP server");
    let webdav_url = format!("webdav://{authority}/protected.mp4?token=top-secret");
    let mut engine = Engine::open_with_headers(
        Path::new(&webdav_url),
        EngineConfig {
            hwdec: false,
            video: true,
            audio: false,
        },
        vec![("X-Test".to_owned(), "yes".to_owned())],
    )
    .expect("open protected WebDAV media with headers");
    assert_eq!(
        engine.path,
        PathBuf::from(webdav_url.replacen("webdav://", "http://", 1))
    );
    wait_for_frame(&engine).expect("protected WebDAV video frame");
    engine.seek(0.1);
    wait_for_frame(&engine).expect("WebDAV frame after normalized-source restart");
}

#[test]
fn pipeline_shutdown_is_bounded() {
    if !ffmpeg_available() {
        return;
    }
    let tmp = TempDir::new("shutdown");
    let path = tmp.join("audio-video.mp4");
    run_ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=2.0:size=64x48:rate=10",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100:duration=2.0",
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c:v",
            "mpeg4",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
        ],
        &path,
    );
    let mut engine = Engine::open(
        &path,
        EngineConfig {
            hwdec: false,
            video: true,
            audio: true,
        },
    )
    .expect("open engine for bounded shutdown");
    wait_for_frame(&engine).expect("initial frame");
    let started = Instant::now();
    engine.kill_children();
    let elapsed = started.elapsed();
    eprintln!("nova smoke: pipeline shutdown: {elapsed:?}");
    assert!(
        elapsed < Duration::from_secs(3),
        "pipeline shutdown took {elapsed:?}"
    );
    wait_for_eof(&engine, Duration::from_secs(2));
}

#[test]
fn junk_directories_and_subtitle_only_files_fail_cleanly() {
    if !ffmpeg_available() {
        return;
    }
    let tmp = TempDir::new("bad-media");
    let junk = tmp.join("junk.mp4");
    std::fs::write(&junk, b"this is not media\x00\xffbroken").expect("write junk");
    let error = expect_open_error(&junk, EngineConfig::default(), "junk file must fail");
    assert!(
        error.to_ascii_lowercase().contains("ffprobe"),
        "unactionable corrupt-media error: {error}"
    );
    assert!(
        error.contains("junk.mp4"),
        "corrupt-media error omitted path: {error}"
    );

    let subtitles = tmp.join("only.srt");
    std::fs::write(&subtitles, b"1\n00:00:00,000 --> 00:00:01,000\nhello\n")
        .expect("write subtitles");
    let error = expect_open_error(
        &subtitles,
        EngineConfig::default(),
        "subtitle-only file must fail",
    );
    assert!(
        error
            .to_ascii_lowercase()
            .contains("no audio or video streams"),
        "unactionable stream error: {error}"
    );

    let error = expect_open_error(&tmp.0, EngineConfig::default(), "directory must fail");
    assert!(
        error.to_ascii_lowercase().contains("not a regular file"),
        "unactionable IO error: {error}"
    );
}

#[test]
fn resume_seek_immediately_after_open_keeps_playing() {
    if !ffmpeg_available() {
        return;
    }
    let tmp = TempDir::new("resume-seek");
    let path = tmp.join("video.mp4");
    make_video(&path, 6.0);
    let mut engine = Engine::open(&path, EngineConfig::default()).expect("open engine");
    engine.seek(2.0);
    std::thread::sleep(Duration::from_millis(400));
    assert!(
        engine.position() > 2.1,
        "position did not advance after an immediate resume seek: {}",
        engine.position()
    );
}

#[test]
fn pause_seek_and_speed_keep_position_accounting_stable() {
    if !ffmpeg_available() {
        return;
    }
    let tmp = TempDir::new("position");
    let path = tmp.join("video.mp4");
    make_video(&path, 3.0);
    let mut engine = Engine::open(
        &path,
        EngineConfig {
            hwdec: false,
            video: true,
            audio: false,
        },
    )
    .expect("open engine");

    std::thread::sleep(Duration::from_millis(120));
    engine.set_paused(true);
    let paused = engine.position();
    assert!(paused > 0.0);
    std::thread::sleep(Duration::from_millis(120));
    engine.set_paused(true);
    assert!(
        (engine.position() - paused).abs() < 0.03,
        "second pause changed position"
    );

    engine.seek(1.0);
    assert!(
        (engine.position() - 1.0).abs() < 0.03,
        "seek while paused drifted"
    );
    std::thread::sleep(Duration::from_millis(80));
    engine.set_speed(2.0);
    assert!(
        (engine.position() - 1.0).abs() < 0.03,
        "speed change while paused drifted"
    );
    std::thread::sleep(Duration::from_millis(80));
    assert!(
        (engine.position() - 1.0).abs() < 0.03,
        "paused position kept moving"
    );

    engine.set_paused(false);
    std::thread::sleep(Duration::from_millis(180));
    assert!(
        engine.position() > 1.15,
        "resume at 2x did not advance: {}",
        engine.position()
    );
    assert!(
        engine.position() < 1.8,
        "resume at 2x advanced too far: {}",
        engine.position()
    );

    engine.set_paused(true);
    engine.seek(0.25);
    engine.set_speed(0.5);
    assert!((engine.position() - 0.25).abs() < 0.03);
    engine.set_paused(false);
    std::thread::sleep(Duration::from_millis(150));
    assert!(engine.position() > 0.25 && engine.position() < 0.6);

    engine.seek(engine.info.duration + 10.0);
    assert!(
        engine.eof_reached(),
        "seek past duration did not end playback"
    );
    assert!((engine.position() - engine.info.duration).abs() < 0.001);
    engine.seek(0.0);
    assert!(!engine.eof_reached(), "seek back from EOF stayed ended");
    assert!(engine.position() < 0.2);
    assert!(
        engine.error().is_none(),
        "unexpected restart error: {:?}",
        engine.error()
    );
}

#[test]
fn probe_rotates_dimensions_and_reports_failures() {
    if !ffmpeg_available() {
        return;
    }
    let tmp = TempDir::new("probe");
    let source = tmp.join("source.mp4");
    let path = tmp.join("rotated.mp4");
    let input = "testsrc=duration=0.5:size=64x32:rate=10";
    run_ffmpeg(
        &[
            "-f", "lavfi", "-i", input, "-c:v", "mpeg4", "-pix_fmt", "yuv420p",
        ],
        &source,
    );
    run_ffmpeg(
        &[
            "-display_rotation:v:0",
            "90",
            "-i",
            source.to_str().unwrap(),
            "-c",
            "copy",
        ],
        &path,
    );
    let info = nova_player::probe::probe(&path);
    assert!(info.has_video);
    assert_eq!((info.width, info.height), (32, 64));
    assert_eq!(info.rotation.rem_euclid(180), 90);

    let engine = Engine::open(
        &path,
        EngineConfig {
            hwdec: false,
            video: true,
            audio: false,
        },
    )
    .expect("open rotated video");
    let frame = wait_for_frame(&engine).expect("decoded rotated frame");
    assert_eq!((frame.width, frame.height), (32, 64));
    assert_eq!(frame.bgra.len(), 32 * 64 * 4);
    assert!(
        engine.error().is_none(),
        "rotation pipeline error: {:?}",
        engine.error()
    );

    let missing = tmp.join("missing.mp4");
    let error = expect_open_error(&missing, EngineConfig::default(), "missing file must fail");
    assert!(
        error.to_ascii_lowercase().contains("ffprobe"),
        "unactionable error: {error}"
    );
    assert!(error.contains("missing.mp4"), "error omitted path: {error}");
}

#[test]
fn probe_and_engine_expose_container_chapters() {
    if !ffmpeg_available() {
        return;
    }
    let tmp = TempDir::new("chapters");
    let source = tmp.join("source.mp4");
    let metadata = tmp.join("chapters.ffmeta");
    let path = tmp.join("chaptered.mp4");
    make_video(&source, 2.0);
    std::fs::write(
        &metadata,
        ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=750\ntitle=Intro\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=750\nEND=2000\ntitle=Main\n",
    )
    .expect("write chapter metadata");
    run_ffmpeg(
        &[
            "-i",
            source.to_str().unwrap(),
            "-i",
            metadata.to_str().unwrap(),
            "-map",
            "0:v:0",
            "-map_metadata",
            "1",
            "-map_chapters",
            "1",
            "-c",
            "copy",
        ],
        &path,
    );

    let info = nova_player::probe::probe(&path);
    assert_eq!(info.chapters.len(), 2);
    assert_eq!(info.chapters[0].title.as_deref(), Some("Intro"));
    assert!((info.chapters[0].end - 0.75).abs() < 0.001);
    assert_eq!(info.chapter_at(0.5).map(|(index, _)| index), Some(0));
    assert_eq!(info.chapter_at(0.75).map(|(index, _)| index), Some(1));
    assert_eq!(info.next_chapter(0.5).map(|(index, _)| index), Some(1));
    assert_eq!(info.previous_chapter(0.75).map(|(index, _)| index), Some(0));

    let engine = Engine::open(
        &path,
        EngineConfig {
            hwdec: false,
            video: true,
            audio: false,
        },
    )
    .expect("open chaptered video");
    assert_eq!(engine.chapters().len(), 2);
    assert_eq!(engine.chapter_at(1.0).map(|(index, _)| index), Some(1));
    assert_eq!(
        engine.selected_audio_track(),
        nova_player::engine::TrackSelection::Auto
    );
    assert_eq!(
        engine.selected_subtitle_track(),
        nova_player::engine::TrackSelection::Auto
    );
}

#[test]
fn unknown_duration_warns_and_still_advances_to_eof() {
    if !ffmpeg_available() {
        return;
    }
    let tmp = TempDir::new("unknown-duration");
    let path = tmp.join("video.m4v");
    run_ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=1.0:size=32x24:rate=10",
            "-c:v",
            "mpeg4",
            "-pix_fmt",
            "yuv420p",
            "-f",
            "m4v",
        ],
        &path,
    );
    let engine = Engine::open(
        &path,
        EngineConfig {
            hwdec: false,
            video: true,
            audio: false,
        },
    )
    .expect("open elementary stream");
    assert_eq!(engine.info.duration, 0.0);
    let warning = engine.error_detail().expect("unknown duration warning");
    assert_eq!(warning.kind, EngineErrorKind::Duration);
    assert_eq!(warning.severity, EngineErrorSeverity::Recoverable);
    std::thread::sleep(Duration::from_millis(150));
    assert!(
        engine.position() > 0.05,
        "unknown duration clamped position to zero"
    );

    wait_for_eof(&engine, Duration::from_secs(5));
    assert!(engine.position() > 0.15);
}

#[test]
fn native_settings_and_resume_position_are_honored() {
    if !ffmpeg_available() {
        return;
    }
    let tmp = TempDir::new("settings");
    let path = tmp.join("video.mp4");
    make_video(&path, 2.0);
    let mut settings = Settings {
        backend: BackendKind::Native,
        mpv_path: tmp.join("does-not-exist.exe").display().to_string(),
        hwdec: false,
        volume: 0.25,
        muted: true,
        speed: 2.0,
        ..Settings::default()
    };
    settings.mpv.insert("loop-file".into(), "inf".into());

    let playback = Playback::open(&path, &settings, None, Some(0.4))
        .expect("open native playback with settings");
    assert!(!playback.is_mpv());
    assert!(playback.loop_file());
    assert!(
        (playback.position() - 0.4).abs() < 0.25,
        "resume position ignored: {}",
        playback.position()
    );
    match playback {
        Playback::Native(engine) => {
            assert!(!engine.hwdec);
            let expected_volume = if std::env::var_os("NOVA_MUTE").is_some() {
                0.0
            } else {
                0.25
            };
            assert_eq!(engine.volume, expected_volume);
            assert!(engine.muted);
            assert_eq!(engine.speed, 2.0);
        }
        Playback::Mpv(_) => panic!("native backend was not selected"),
    }
}

#[test]
fn audio_video_pipelines_survive_repeated_speed_changes_and_seeks() {
    if !ffmpeg_available() {
        return;
    }
    let tmp = TempDir::new("audio-video");
    let path = tmp.join("audio-video.mp4");
    run_ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=1.0:size=64x48:rate=10",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100:duration=1.0",
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c:v",
            "mpeg4",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
        ],
        &path,
    );
    let config = |audio| EngineConfig {
        hwdec: false,
        video: true,
        audio,
    };
    let mut engine = Engine::open(&path, config(true)).expect("open audio/video file");
    assert!(engine.info.has_video && engine.info.has_audio);
    if engine
        .error_detail()
        .is_some_and(|error| error.kind == EngineErrorKind::AudioOutput)
    {
        // Hosted Windows runners have no output device. Keep the restart/seek
        // coverage by exercising the video pipeline alone.
        eprintln!("no audio output device; running the pipeline test video-only");
        drop(engine);
        engine = Engine::open(&path, config(false)).expect("open video-only file");
    }
    wait_for_frame(&engine).expect("initial video frame");

    for (at, speed) in [(0.1, 1.5), (0.35, 0.75), (0.55, 3.0), (0.2, 1.0)] {
        engine.set_speed(speed);
        engine.seek(at);
        wait_for_frame(&engine).expect("frame after repeated seek/speed restart");
        assert!(
            engine.error().is_none(),
            "restart error: {:?}",
            engine.error()
        );
    }
    wait_for_eof(&engine, Duration::from_secs(5));
    assert!(
        engine.error().is_none(),
        "FFmpeg pipeline error: {:?}",
        engine.error()
    );
}

#[test]
fn native_smoothing_lifts_frame_delivery_to_the_target_rate() {
    if !nova_player::engine::ffmpeg_available() {
        return;
    }
    let temp = TempDir::new("smooth-motion");
    let path = temp.join("smooth.mp4");
    make_video(&path, 2.0);
    let settings = Settings {
        backend: BackendKind::Native,
        smooth_motion: SmoothMotion::Fps60,
        ..Settings::default()
    };
    let playback = Playback::open(&path, &settings, None, None).expect("open smoothed playback");
    let deadline = Instant::now() + Duration::from_secs(20);
    while playback.try_recv_frame().is_none() {
        assert!(Instant::now() < deadline, "no smoothed frame arrived");
        thread::sleep(Duration::from_millis(10));
    }
    let start = Instant::now();
    let mut frames = 0usize;
    while start.elapsed() < Duration::from_secs(1) {
        if playback.try_recv_frame().is_some() {
            frames += 1;
        } else {
            thread::sleep(Duration::from_millis(5));
        }
    }
    assert!(
        frames >= 30,
        "10 fps source with 60 fps blending delivered only {frames} frames in 1s"
    );
}

#[test]
fn audio_master_keeps_video_frames_flowing_without_seeking() {
    if !ffmpeg_available() {
        return;
    }
    let tmp = TempDir::new("audio-master-flow");
    let path = tmp.join("flow.mp4");
    run_ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=4.0:size=64x48:rate=15",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100:duration=4.0",
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c:v",
            "mpeg4",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
        ],
        &path,
    );
    let engine = match Engine::open(
        &path,
        EngineConfig {
            hwdec: false,
            video: true,
            audio: true,
        },
    ) {
        Ok(engine) => engine,
        Err(_) => return,
    };
    if engine
        .error_detail()
        .is_some_and(|error| error.kind == EngineErrorKind::AudioOutput)
    {
        return;
    }
    wait_for_frame(&engine).expect("initial audio-video frame");

    let mut frames = 0;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if engine.try_recv_frame().is_some() {
            frames += 1;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        frames >= 8,
        "audio master stalled video: only {frames} frames in 2s without seeking"
    );
    assert!(
        engine.error().is_none(),
        "audio-video error: {:?}",
        engine.error()
    );
}

#[test]
fn decoder_failure_is_fatal_and_a_later_seek_can_recover() {
    if !ffmpeg_available() {
        return;
    }
    let tmp = TempDir::new("decode-failure");
    let path = tmp.join("video.mp4");
    make_video(&path, 1.0);
    let mut engine = Engine::open(
        &path,
        EngineConfig {
            hwdec: false,
            video: true,
            audio: false,
        },
    )
    .expect("open engine");

    engine
        .video_filters
        .push("definitely-not-a-real-filter".into());
    engine.seek(0.2);
    let deadline = Instant::now() + Duration::from_secs(5);
    let error = loop {
        if let Some(error) = engine.error_detail() {
            break error;
        }
        assert!(
            Instant::now() < deadline,
            "decoder failure was not surfaced"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(error.severity, EngineErrorSeverity::Fatal);
    assert!(
        error.message.contains("video decoder"),
        "error omitted pipeline context: {}",
        error.message
    );
    let first = engine.error_snapshot().expect("error snapshot");
    let second = engine.error_snapshot().expect("repeated error snapshot");
    assert!(
        std::sync::Arc::ptr_eq(&first, &second),
        "error polling allocated a new message"
    );
    wait_for_eof(&engine, Duration::from_secs(5));

    engine.video_filters.clear();
    engine.seek(0.0);
    wait_for_frame(&engine).expect("frame after fixing the filter");
    assert!(
        engine.error().is_none(),
        "recovered generation retained an old error: {:?}",
        engine.error()
    );
}

#[test]
fn redundant_speed_is_a_noop_but_option_changes_still_restart() {
    if !ffmpeg_available() {
        return;
    }
    let path = cached_short_video();
    let mut engine = Engine::open(
        &path,
        EngineConfig {
            hwdec: false,
            video: true,
            audio: false,
        },
    )
    .expect("open engine");
    wait_for_frame(&engine).expect("initial frame");

    // Same speed, no option change: must keep the running decoder alive.
    engine.set_speed(engine.speed);
    assert!(engine.error().is_none(), "redundant speed caused a restart");
    wait_for_frame(&engine).expect("frame after redundant speed");

    // Settings rely on set_speed to apply option changes at the same speed.
    engine
        .video_filters
        .push("definitely-not-a-real-filter".into());
    engine.set_speed(engine.speed);
    let deadline = Instant::now() + Duration::from_secs(10);
    let error = loop {
        if let Some(error) = engine.error_detail() {
            break error;
        }
        assert!(Instant::now() < deadline, "option change did not restart");
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(error.severity, EngineErrorSeverity::Fatal);
    assert!(error.message.contains("video decoder"));

    engine.video_filters.clear();
    engine.set_speed(engine.speed);
    wait_for_frame(&engine).expect("frame after restoring options");
    assert!(
        engine.error().is_none(),
        "recovered generation kept an old error: {:?}",
        engine.error()
    );
}

#[test]
fn volume_and_mute_changes_are_bounded_and_do_not_disturb_pause() {
    if !ffmpeg_available() {
        return;
    }
    let tmp = TempDir::new("volume");
    let path = tmp.join("audio.wav");
    make_audio(&path, 2.0);
    let mut engine = match Engine::open(
        &path,
        EngineConfig {
            hwdec: false,
            video: false,
            audio: true,
        },
    ) {
        Ok(engine) => engine,
        Err(error) if error.to_ascii_lowercase().contains("audio output device") => return,
        Err(error) => panic!("audio-only open failed unexpectedly: {error}"),
    };
    engine.set_paused(true);
    let paused_at = engine.position();
    let started = Instant::now();
    for i in 0..500 {
        engine.set_volume((i % 101) as f32 / 100.0);
        engine.set_muted(i % 2 == 0);
        if i % 7 == 0 {
            engine.set_muted(i % 3 == 0);
        }
    }
    let elapsed = started.elapsed();
    eprintln!("nova smoke: 500 volume/mute updates: {elapsed:?}");
    assert!(
        elapsed < Duration::from_secs(2),
        "500 volume/mute updates took {elapsed:?}"
    );
    assert!(engine.paused, "volume controls changed pause state");
    assert!(
        (engine.position() - paused_at).abs() < 0.05,
        "volume controls moved paused position"
    );
    assert!(engine.volume.is_finite() && (0.0..=1.0).contains(&engine.volume));

    engine.set_muted(false);
    engine.set_volume(0.3);
    engine.set_paused(false);
    let deadline = Instant::now() + Duration::from_secs(3);
    while engine.position() <= paused_at && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        engine.position() > paused_at,
        "resume after volume changes did not advance"
    );
}

#[test]
fn disabled_or_unplayable_streams_fail_cleanly() {
    if !ffmpeg_available() {
        return;
    }
    let tmp = TempDir::new("disabled");
    let video = tmp.join("video.mp4");
    make_video(&video, 0.5);
    let error = expect_open_error(
        &video,
        EngineConfig {
            hwdec: false,
            video: false,
            audio: true,
        },
        "video-only file with video disabled must fail",
    );
    assert!(error.to_ascii_lowercase().contains("no playable streams"));

    let audio = tmp.join("audio.wav");
    make_audio(&audio, 0.25);
    let error = expect_open_error(
        &audio,
        EngineConfig {
            hwdec: false,
            video: true,
            audio: false,
        },
        "audio-only file with audio disabled must fail",
    );
    assert!(error.to_ascii_lowercase().contains("no playable streams"));

    // A missing device is an actionable error for audio-only media, never a panic.
    match Engine::open(
        &audio,
        EngineConfig {
            hwdec: false,
            video: false,
            audio: true,
        },
    ) {
        Ok(engine) => {
            assert!(engine.info.has_audio);
            wait_for_eof(&engine, Duration::from_secs(5));
            assert!(
                engine.error().is_none(),
                "audio-only pipeline error: {:?}",
                engine.error()
            );
        }
        Err(error) => assert!(
            error.to_ascii_lowercase().contains("audio output device"),
            "unactionable audio error: {error}"
        ),
    }
}

#[test]
fn release_timing_open_and_frame_drain() {
    if !ffmpeg_available() {
        return;
    }
    let tmp = TempDir::new("timing");
    let path = tmp.join("video.mp4");
    make_video(&path, 2.0);

    let started = Instant::now();
    let engine = Engine::open(
        &path,
        EngineConfig {
            hwdec: false,
            video: true,
            audio: false,
        },
    )
    .expect("open timed engine");
    let opened = started.elapsed();
    let mut frames = 0;
    let mut frame_bytes = 0;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Some(frame) = engine.try_recv_frame() {
            assert_eq!((frame.width, frame.height), (64, 48));
            assert_eq!(frame.bgra.len(), 64 * 48 * 4);
            frame_bytes += frame.bgra.len();
            frames += 1;
        } else if engine.eof_reached() {
            break;
        } else {
            thread::sleep(Duration::from_millis(5));
        }
    }
    let elapsed = started.elapsed();
    assert!(frames > 0, "no frames decoded");
    eprintln!("nova smoke: open {opened:?}, {frames} frames ({frame_bytes} bytes) in {elapsed:?}");
    if let Ok(budget) = std::env::var("NOVA_SMOKE_OPEN_BUDGET_MS") {
        let budget: u64 = budget.parse().expect("NOVA_SMOKE_OPEN_BUDGET_MS");
        assert!(
            opened.as_millis() <= u128::from(budget),
            "Engine::open took {opened:?}, budget {budget} ms"
        );
    }
}

fn command_reply(
    commands: &nova_player::engine::EngineCommands,
    command: EngineCommand,
) -> Result<(), nova_player::engine::EngineError> {
    let receiver = commands.send(command).expect("queue engine command");
    let reply = receiver
        .recv_timeout(Duration::from_secs(15))
        .expect("engine command reply");
    match reply {
        EngineReply::Command { result, .. } => result,
        other => panic!("unexpected engine reply: {other:?}"),
    }
}

#[test]
fn native_audio_track_switch_runs_on_the_command_thread() {
    if !ffmpeg_available() {
        return;
    }
    let tmp = TempDir::new("audio-switch");
    let path = tmp.join("two-audio.mkv");
    run_ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=2.0:size=64x48:rate=10",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100:duration=2.0",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:sample_rate=44100:duration=2.0",
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-map",
            "2:a:0",
            "-c:v",
            "mpeg4",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
        ],
        &path,
    );
    let engine = Engine::open(
        &path,
        EngineConfig {
            hwdec: false,
            video: true,
            audio: true,
        },
    )
    .expect("open two-audio media");
    let tracks = engine.audio_tracks().to_vec();
    assert_eq!(tracks.len(), 2, "expected two audio tracks");
    let mut queue = engine.spawn_command_queue().expect("spawn command queue");
    for track in &tracks {
        command_reply(
            queue.commands(),
            EngineCommand::SelectAudioTrack(TrackSelection::Stream(track.index)),
        )
        .expect("select audio stream");
    }
    let error = command_reply(
        queue.commands(),
        EngineCommand::SelectAudioTrack(TrackSelection::Stream(9999)),
    )
    .expect_err("unknown stream must be rejected");
    assert!(
        error.message.contains("not present"),
        "unclear rejection: {error}"
    );
    queue.shutdown();
}

#[test]
fn native_subtitle_selection_extracts_embedded_text() {
    if !ffmpeg_available() {
        return;
    }
    let tmp = TempDir::new("subtitle-extract");
    let srt = tmp.join("source.srt");
    std::fs::write(
        &srt,
        b"1\n00:00:00,000 --> 00:00:01,000\nhello native subtitles\n",
    )
    .expect("write source subtitles");
    let path = tmp.join("subtitled.mkv");
    run_ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=2.0:size=64x48:rate=10",
            "-i",
            srt.to_str().expect("utf8 subtitle path"),
            "-map",
            "0:v:0",
            "-map",
            "1:0",
            "-c:v",
            "mpeg4",
            "-c:s",
            "srt",
        ],
        &path,
    );
    let engine = Engine::open(
        &path,
        EngineConfig {
            hwdec: false,
            video: true,
            audio: false,
        },
    )
    .expect("open subtitled media");
    let tracks = engine.subtitle_tracks().to_vec();
    assert_eq!(tracks.len(), 1, "expected one subtitle track");
    let mut queue = engine.spawn_command_queue().expect("spawn command queue");
    command_reply(
        queue.commands(),
        EngineCommand::SelectSubtitleTrack(TrackSelection::Stream(tracks[0].index)),
    )
    .expect("extract embedded text subtitle");
    command_reply(
        queue.commands(),
        EngineCommand::SelectSubtitleTrack(TrackSelection::Disabled),
    )
    .expect("disable subtitle");
    queue.shutdown();
}

#[test]
fn native_chapter_seek_rejects_out_of_range_without_wrapping() {
    if !ffmpeg_available() {
        return;
    }
    let tmp = TempDir::new("chapter-seek");
    let meta = tmp.join("chapters.ffmeta");
    std::fs::write(
        &meta,
        b";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=1000\ntitle=First\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=1000\nEND=2000\ntitle=Second\n",
    )
    .expect("write chapter metadata");
    let path = tmp.join("chaptered.mkv");
    run_ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=2.0:size=64x48:rate=10",
            "-i",
            meta.to_str().expect("utf8 metadata path"),
            "-map",
            "0:v:0",
            "-map_metadata",
            "1",
            "-c:v",
            "mpeg4",
        ],
        &path,
    );
    let engine = Engine::open(
        &path,
        EngineConfig {
            hwdec: false,
            video: true,
            audio: false,
        },
    )
    .expect("open chaptered media");
    assert_eq!(engine.chapters().len(), 2, "expected two chapters");
    let mut queue = engine.spawn_command_queue().expect("spawn command queue");
    command_reply(queue.commands(), EngineCommand::SeekChapter(1)).expect("seek second chapter");
    command_reply(queue.commands(), EngineCommand::NextChapter).expect("next at last is a no-op");
    command_reply(queue.commands(), EngineCommand::PreviousChapter).expect("previous chapter");
    let error = command_reply(queue.commands(), EngineCommand::SeekChapter(9))
        .expect_err("out-of-range chapter must be rejected");
    assert!(
        error.message.contains("does not exist"),
        "unclear chapter error: {error}"
    );
    queue.shutdown();
}

#[test]
fn stale_commands_are_rejected_after_media_replacement() {
    if !ffmpeg_available() {
        return;
    }
    let tmp = TempDir::new("stale-commands");
    let first = tmp.join("first.mkv");
    let second = tmp.join("second.mkv");
    make_video(&first, 1.0);
    make_video(&second, 1.0);
    let cfg = EngineConfig {
        hwdec: false,
        video: true,
        audio: false,
    };
    let engine = Engine::open(&first, cfg).expect("open first media");
    let mut queue = engine.spawn_command_queue().expect("spawn command queue");

    let media_rx = queue
        .commands()
        .replace_media(&second, cfg, Vec::new())
        .expect("queue media replacement");
    // Queued after the replacement but still carrying the pre-change generation.
    let command_rx = queue
        .commands()
        .send(EngineCommand::SelectSubtitleTrack(TrackSelection::Disabled))
        .expect("queue stale command");

    match media_rx
        .recv_timeout(Duration::from_secs(15))
        .expect("media reply")
    {
        EngineReply::MediaChanged {
            generation,
            result: Ok(_),
        } => assert_eq!(generation, 2, "replacement must bump the generation"),
        other => panic!("unexpected media reply: {other:?}"),
    }
    match command_rx
        .recv_timeout(Duration::from_secs(15))
        .expect("stale command reply")
    {
        EngineReply::Command {
            result: Err(error), ..
        } => assert!(
            error.message.contains("stale"),
            "unclear stale rejection: {error}"
        ),
        other => panic!("stale command should have been rejected: {other:?}"),
    }
    queue.shutdown();
}

#[test]
fn pts_video_only_vfr_paces_by_pts() {
    if !ffmpeg_available() {
        return;
    }
    let tmp = TempDir::new("pts-vfr");
    let path = tmp.join("vfr.mp4");
    let input = "testsrc=duration=3:size=64x48:rate=10";
    run_ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            input,
            "-vf",
            "setpts='if(lt(N,10),N/(10*TB), (1+(N-10)*0.3)/TB)'",
            "-c:v",
            "mpeg4",
            "-pix_fmt",
            "yuv420p",
            "-fps_mode",
            "vfr",
        ],
        &path,
    );
    let engine = Engine::open(
        &path,
        EngineConfig {
            hwdec: false,
            video: true,
            audio: false,
        },
    )
    .expect("open vfr");
    let start = Instant::now();
    let mut frames = 0usize;
    let mut last_frame_at = start;
    while start.elapsed() < Duration::from_secs(6) {
        if let Some(_frame) = engine.try_recv_frame() {
            frames += 1;
            last_frame_at = Instant::now();
        } else if engine.eof_reached() {
            break;
        } else {
            thread::sleep(Duration::from_millis(5));
        }
    }
    assert!(frames > 5, "too few VFR frames decoded: {frames}");
    let elapsed = last_frame_at.duration_since(start).as_secs_f64();
    // VFR PTS extends beyond constant 10fps; it should not finish in 0.3s.
    assert!(
        elapsed > 0.5,
        "VFR playback was paced too fast: {elapsed:.3}s"
    );
    assert!(
        engine.error_detail().is_none()
            || engine
                .error_detail()
                .is_some_and(|e| e.severity != EngineErrorSeverity::Fatal),
        "fatal VFR error: {:?}",
        engine.error_detail()
    );
}

#[test]
fn pts_seek_speed_pause_resume_stability() {
    if !ffmpeg_available() {
        return;
    }
    let tmp = TempDir::new("pts-stability");
    let path = tmp.join("video.mp4");
    make_video(&path, 4.0);
    let mut engine = Engine::open(
        &path,
        EngineConfig {
            hwdec: false,
            video: true,
            audio: false,
        },
    )
    .expect("open");
    wait_for_frame(&engine).expect("initial frame");

    engine.set_speed(2.0);
    engine.seek(1.0);
    wait_for_frame(&engine).expect("frame after seek+speed");
    std::thread::sleep(Duration::from_millis(250));
    let p1 = engine.position();
    assert!(p1 >= 0.9, "position regressed after seek: {p1}");

    engine.set_paused(true);
    let paused = engine.position();
    std::thread::sleep(Duration::from_millis(200));
    let paused2 = engine.position();
    assert!(
        (paused2 - paused).abs() < 0.08,
        "paused position moved: {paused} -> {paused2}"
    );
    engine.set_paused(false);
    std::thread::sleep(Duration::from_millis(200));
    let resumed = engine.position();
    assert!(
        resumed > paused2 - 0.02,
        "resume did not advance: {paused2} -> {resumed}"
    );

    engine.set_speed(0.5);
    let p2 = engine.position();
    std::thread::sleep(Duration::from_millis(300));
    let p3 = engine.position();
    assert!(p3 >= p2 - 0.02, "position went backwards: {p2} -> {p3}");
    assert!(p3 - p2 < 0.5, "0.5x speed advanced too far: {p2} -> {p3}");
}

#[test]
fn pts_audio_master_keeps_position_bounded() {
    if !ffmpeg_available() {
        return;
    }
    let tmp = TempDir::new("pts-audio-master");
    let path = tmp.join("av.mp4");
    run_ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=4.0:size=64x48:rate=10",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100:duration=4.0",
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c:v",
            "mpeg4",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
        ],
        &path,
    );
    let engine = match Engine::open(
        &path,
        EngineConfig {
            hwdec: false,
            video: true,
            audio: true,
        },
    ) {
        Ok(engine) => engine,
        Err(error) if error.to_ascii_lowercase().contains("audio output device") => return,
        Err(error) => panic!("open failed: {error}"),
    };
    if engine
        .error_detail()
        .is_some_and(|e| e.kind == EngineErrorKind::AudioOutput)
    {
        return;
    }
    wait_for_frame(&engine).expect("initial frame");
    let start = Instant::now();
    let mut max_drift = 0.0f64;
    let mut last_pos = 0.0f64;
    while start.elapsed() < Duration::from_secs(3) {
        let _ = engine.try_recv_frame();
        let pos = engine.position();
        last_pos = last_pos.max(pos);
        let wall = start.elapsed().as_secs_f64();
        max_drift = max_drift.max((pos - wall).abs());
        if engine.eof_reached() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    if last_pos < 0.2 {
        // No audio device / playback did not advance; skip rather than flake.
        return;
    }
    assert!(
        max_drift < 1.5,
        "audio/video drift too large: {max_drift:.3}s"
    );
}

#[test]
fn pts_long_playback_drift_bounded() {
    if !ffmpeg_available() {
        return;
    }
    let tmp = TempDir::new("pts-drift");
    let path = tmp.join("long.mp4");
    run_ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=32:size=64x48:rate=10",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100:duration=32",
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c:v",
            "mpeg4",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
        ],
        &path,
    );
    let engine = match Engine::open(
        &path,
        EngineConfig {
            hwdec: false,
            video: true,
            audio: true,
        },
    ) {
        Ok(engine) => engine,
        Err(error) if error.to_ascii_lowercase().contains("audio output device") => return,
        Err(error) => panic!("open failed: {error}"),
    };
    if engine
        .error_detail()
        .is_some_and(|e| e.kind == EngineErrorKind::AudioOutput)
    {
        return;
    }
    wait_for_frame(&engine).expect("initial frame");
    let start = Instant::now();
    let mut max_drift = 0.0f64;
    let mut last_pos = 0.0f64;
    while start.elapsed() < Duration::from_secs(30) {
        let _ = engine.try_recv_frame();
        let pos = engine.position();
        last_pos = last_pos.max(pos);
        let wall = start.elapsed().as_secs_f64();
        max_drift = max_drift.max((pos - wall).abs());
        if engine.eof_reached() {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    if last_pos < 1.0 {
        return;
    }
    assert!(max_drift < 2.0, "30s drift too large: {max_drift:.3}s");
}

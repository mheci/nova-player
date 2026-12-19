//! Local open, probe, metadata and thumbnails with FFmpeg removed from `PATH`.
//! One process-wide environment guard serializes this test; other integration
//! test binaries are separate processes.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nova_player::health_check::{HealthChecker, Status};
use nova_player::media_tags;
use nova_player::playback::Playback;
use nova_player::probe;
use nova_player::settings::Settings;
use nova_player::thumbnail_service::{ThumbnailRequest, ThumbnailService};

static ENV: Mutex<()> = Mutex::new(());

struct StripFfmpeg {
    path: Option<OsString>,
    ffmpeg: Option<OsString>,
    engine: Option<OsString>,
}

impl StripFfmpeg {
    fn new() -> Self {
        std::env::set_var("NOVA_MUTE", "1");
        let previous = Self {
            path: std::env::var_os("PATH"),
            ffmpeg: std::env::var_os("NOVA_FFMPEG"),
            engine: std::env::var_os("NOVA_ENGINE"),
        };
        std::env::set_var("PATH", "");
        let missing = std::env::temp_dir().join(format!(
            "nova-no-ffmpeg-{}-{}",
            std::process::id(),
            std::process::id()
        ));
        std::env::set_var("NOVA_FFMPEG", &missing);
        std::env::remove_var("NOVA_ENGINE");
        previous
    }
}

impl Drop for StripFfmpeg {
    fn drop(&mut self) {
        match self.path.take() {
            Some(path) => std::env::set_var("PATH", path),
            None => std::env::remove_var("PATH"),
        }
        match self.ffmpeg.take() {
            Some(ffmpeg) => std::env::set_var("NOVA_FFMPEG", ffmpeg),
            None => std::env::remove_var("NOVA_FFMPEG"),
        }
        match self.engine.take() {
            Some(engine) => std::env::set_var("NOVA_ENGINE", engine),
            None => std::env::remove_var("NOVA_ENGINE"),
        }
    }
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("crates/nova-app-engine/tests/data")
        .join(name)
}

fn tagged_fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("crates/nova-media/tests/data")
        .join(name)
}

#[test]
fn local_open_probe_metadata_and_thumbnail_need_no_ffmpeg() {
    let _serial = ENV.lock().unwrap_or_else(|error| error.into_inner());
    let _stripped = StripFfmpeg::new();
    let source = fixture("h264_aac_720p_3s.mp4");
    assert!(source.is_file(), "missing fixture {}", source.display());

    let info = probe::probe(&source);
    assert!(info.duration > 2.5, "local duration: {}", info.duration);
    assert!(info.has_video && info.has_audio);

    let json = probe::probe_json(&source, Duration::from_secs(5)).expect("local metadata");
    media_tags::parse_ffprobe_json(&json).expect("local metadata JSON parses");

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let cache =
        std::env::temp_dir().join(format!("nova-local-thumb-{}-{}", std::process::id(), nanos));
    let service = ThumbnailService::new(&cache);
    let thumb = service
        .request(ThumbnailRequest::at(&source, 1.0))
        .expect("thumbnail request")
        .wait()
        .expect("local thumbnail");
    let bytes = std::fs::read(&thumb).expect("thumbnail bytes");
    assert!(bytes.starts_with(&[0x89, b'P', b'N', b'G']));
    service.shutdown();

    let player = Playback::open(&source, &Settings::default(), None, None)
        .expect("local playback without FFmpeg");
    assert_eq!(player.backend(), "Rust");
    let deadline = Instant::now() + Duration::from_secs(15);
    while player.frames_sent() == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(player.frames_sent() > 0, "no decoded local frames");
    drop(player);

    // A remote source is still on the FFmpeg path and reports the dependency
    // instead of silently falling back to the Rust demuxer.
    let remote = Path::new("https://example.test/a.mp4?token=secret");
    let error = Playback::open(remote, &Settings::default(), None, None)
        .err()
        .expect("remote playback must require FFmpeg");
    assert!(
        error.to_ascii_lowercase().contains("ffmpeg"),
        "remote error should name the FFmpeg requirement: {error}"
    );
    let info = probe::probe(remote);
    assert_eq!(info.duration, 0.0);
    assert!(!info.has_video);

    // The real health probe must see a missing binary as "not installed", not
    // as a failed version check.
    let report = HealthChecker::system(Duration::from_secs(5)).refresh();
    let ffmpeg = report
        .checks
        .iter()
        .find(|check| check.id == "ffmpeg")
        .expect("ffmpeg health check");
    assert_eq!(ffmpeg.status, Status::Skip, "{}", ffmpeg.message);
    assert!(ffmpeg.message.contains("remote URLs"), "{}", ffmpeg.message);
    let _ = std::fs::remove_dir_all(&cache);
}

#[test]
fn tagged_mkv_mp3_and_m4a_metadata_survives_the_local_probe_path() {
    let _serial = ENV.lock().unwrap_or_else(|error| error.into_inner());
    let _stripped = StripFfmpeg::new();
    for name in ["tagged.mkv", "tagged.mp3", "tagged.m4a"] {
        let path = tagged_fixture(name);
        let json = probe::probe_json(&path, Duration::from_secs(5))
            .unwrap_or_else(|error| panic!("{name} metadata: {error}"));
        let tags = media_tags::parse_ffprobe_json(&json).expect("ffprobe-shaped JSON");
        assert_eq!(tags.title.as_deref(), Some("Rust Probe Title"), "{name}");
        assert_eq!(tags.artist.as_deref(), Some("Rust Probe Artist"), "{name}");
        assert_eq!(tags.album.as_deref(), Some("Rust Probe Album"), "{name}");
    }
}

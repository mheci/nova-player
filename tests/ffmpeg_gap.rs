//! Named local gap: containers the Rust demuxer cannot read still probe and
//! thumbnail through FFmpeg when it is installed. Skips when FFmpeg is absent.

use std::process::Command;
use std::time::Duration;

use nova_player::media_tags;
use nova_player::probe;
use nova_player::thumbnail_service::{ThumbnailOptions, ThumbnailRequest, ThumbnailService};

fn ffmpeg_ready() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|output| output.status.success())
}

#[test]
fn unsupported_local_avi_still_probes_and_thumbnails() {
    if !ffmpeg_ready() {
        eprintln!("skipping named-gap check: FFmpeg is not installed");
        return;
    }
    let root = std::env::temp_dir().join(format!(
        "nova-ffmpeg-gap-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).expect("temp root");
    let source = root.join("clip.avi");
    let status = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=1:size=64x48:rate=10",
            "-c:v",
            "mpeg4",
            "-pix_fmt",
            "yuv420p",
            "-y",
        ])
        .arg(&source)
        .status()
        .expect("generate AVI");
    assert!(status.success(), "could not generate the AVI fixture");

    let info = probe::probe(&source);
    assert!(info.duration > 0.5, "local AVI duration fell back to 0");
    assert!(info.has_video);

    let json = probe::probe_json(&source, Duration::from_secs(5)).expect("AVI metadata fallback");
    media_tags::parse_ffprobe_json(&json).expect("ffprobe-shaped fallback JSON");

    let service = ThumbnailService::new(root.join("cache"));
    let thumb = service
        .request(ThumbnailRequest::at(&source, 0.2))
        .expect("AVI thumbnail request")
        .wait()
        .expect("AVI thumbnail fallback");
    assert!(thumb.is_file());
    service.shutdown();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn rotated_local_thumbnail_is_upright() {
    if !ffmpeg_ready() {
        eprintln!("skipping rotation check: FFmpeg is not installed");
        return;
    }
    let root = std::env::temp_dir().join(format!(
        "nova-rotation-thumb-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).expect("temp root");
    let source = root.join("source.mp4");
    let rotated = root.join("rotated.mp4");
    for (args, target) in [
        (
            vec![
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=0.5:size=64x32:rate=10",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-y",
            ],
            &source,
        ),
        (
            vec![
                "-hide_banner",
                "-loglevel",
                "error",
                "-display_rotation:v:0",
                "90",
                "-i",
                source.to_str().expect("UTF-8 path"),
                "-c",
                "copy",
                "-y",
            ],
            &rotated,
        ),
    ] {
        assert!(
            Command::new("ffmpeg")
                .args(args)
                .arg(target)
                .status()
                .expect("ffmpeg")
                .success(),
            "could not generate the rotated fixture"
        );
    }

    let service = ThumbnailService::new(root.join("cache"));
    let thumb = service
        .request(
            ThumbnailRequest::at(&rotated, 0.1).with_options(ThumbnailOptions {
                max_dimension: 640,
                ..ThumbnailOptions::default()
            }),
        )
        .expect("thumbnail request")
        .wait()
        .expect("rotated thumbnail");
    let png = std::fs::read(&thumb).expect("thumbnail bytes");
    let width = u32::from_be_bytes(png[16..20].try_into().expect("PNG width"));
    let height = u32::from_be_bytes(png[20..24].try_into().expect("PNG height"));
    assert_eq!(
        (width, height),
        (32, 64),
        "thumbnail must follow display rotation"
    );
    service.shutdown();
    let _ = std::fs::remove_dir_all(root);
}

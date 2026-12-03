//! End-to-end HTTP range playback: local TcpListener + real 1080p fixture.

mod support;

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nova_url_playback::{
    HttpConfig, MediaOutput, SourceError, Track, TrackKind, UrlPlayback, UrlPlaybackError, MAX_READ,
};
use support::{range_from_request, Request, Response, Server, WriteMode};

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name)
}

fn serve_media(request: &Request, bytes: &[u8]) -> Response {
    match request.method.as_str() {
        "HEAD" => Response::new(200)
            .header("Content-Length", bytes.len())
            .header("Accept-Ranges", "bytes"),
        "GET" => match range_from_request(request, bytes.len()) {
            Some((start, end)) => Response::new(206)
                .header(
                    "Content-Range",
                    format!("bytes {start}-{end}/{}", bytes.len()),
                )
                .header("Content-Length", end - start + 1)
                .body(bytes[start..=end].to_vec()),
            None => Response::new(416)
                .header("Content-Range", format!("bytes */{}", bytes.len()))
                .header("Content-Length", 0),
        },
        _ => Response::new(405),
    }
}

fn output_seconds(output: &MediaOutput, tracks: &[Track]) -> f64 {
    let tick = tracks
        .iter()
        .find(|track| track.id == output.track_id())
        .and_then(|track| track.time_base)
        .map_or(0.0, |(numerator, denominator)| {
            if denominator == 0 {
                0.0
            } else {
                numerator as f64 / denominator as f64
            }
        });
    output.pts() as f64 * tick
}

#[derive(Default)]
struct Decoded {
    video: usize,
    audio_blocks: usize,
    audio_frames: usize,
    first_video: Option<f64>,
    last_video: Option<f64>,
}

fn decode_until(playback: &mut UrlPlayback, seconds: f64) -> Decoded {
    let mut decoded = Decoded::default();
    while let Some(output) = playback.next_output().expect("decode output") {
        let pts = output_seconds(&output, playback.tracks());
        match &output {
            MediaOutput::Video(_) => {
                decoded.video += 1;
                decoded.first_video.get_or_insert(pts);
                decoded.last_video = Some(pts);
            }
            MediaOutput::Audio(block) => {
                decoded.audio_blocks += 1;
                decoded.audio_frames += block.frames;
            }
        }
        if pts >= seconds {
            break;
        }
    }
    decoded
}

fn next_video_pts(playback: &mut UrlPlayback) -> Option<f64> {
    loop {
        let output = playback.next_output().expect("decode after seek")?;
        let pts = output_seconds(&output, playback.tracks());
        if matches!(output, MediaOutput::Video(_)) {
            return Some(pts);
        }
    }
}

#[test]
fn session_is_send() {
    fn assert_send<T: Send>() {}
    assert_send::<UrlPlayback>();
}

#[test]
fn rejects_non_http_schemes() {
    let error = UrlPlayback::open("file:///tmp/video.mp4").unwrap_err();
    assert!(
        matches!(
            error,
            UrlPlaybackError::Source(SourceError::UnsupportedScheme)
        ),
        "{error:?}"
    );
}

#[test]
fn follows_redirects_and_probes_without_a_path_extension() {
    let bytes = Arc::new(fs::read(fixture("h264_1080p_32s.mp4")).expect("read fixture"));
    let served = Arc::clone(&bytes);
    let server = Server::start(move |request| match request.path_only() {
        "/start" => Response::new(302).header("Location", "/media.mp4?token=secret-token"),
        "/media.mp4" => serve_media(request, served.as_slice()),
        _ => Response::new(404),
    });

    let mut playback =
        UrlPlayback::open(server.url("/start?token=secret-token")).expect("open via redirect");
    assert_eq!(playback.label(), "http://127.0.0.1");
    assert!(
        playback
            .duration_seconds()
            .is_some_and(|duration| duration > 30.0),
        "{:?}",
        playback.duration_seconds()
    );
    let output = playback.next_output().expect("decode").expect("an output");
    assert!(matches!(
        output,
        MediaOutput::Video(_) | MediaOutput::Audio(_)
    ));
    assert!(server.request_count() >= 3);
}

#[test]
fn redirect_loops_are_rejected_without_leaking_the_url() {
    let server =
        Server::start(|_| Response::new(302).header("Location", "/loop?token=secret-token"));
    let error = UrlPlayback::open(server.url("/loop?token=secret-token")).unwrap_err();
    assert!(
        matches!(error, UrlPlaybackError::Source(SourceError::RedirectLimit)),
        "{error:?}"
    );
    let text = error.to_string();
    assert!(!text.contains("secret-token"), "{text}");
    assert!(!text.contains("/loop"), "{text}");
}

#[test]
fn timeouts_are_reported_without_leaking_the_url() {
    let bytes = Arc::new(fs::read(fixture("h264_1080p_32s.mp4")).expect("read fixture"));
    let served = Arc::clone(&bytes);
    let server =
        Server::start(
            move |request| match (request.method.as_str(), request.path_only()) {
                ("HEAD", "/slow.mp4") => Response::new(200)
                    .header("Content-Length", served.len())
                    .header("Accept-Ranges", "bytes"),
                ("GET", "/slow.mp4") => match range_from_request(request, served.len()) {
                    Some((start, end)) => Response::new(206)
                        .header(
                            "Content-Range",
                            format!("bytes {start}-{end}/{}", served.len()),
                        )
                        .header("Content-Length", end - start + 1)
                        .body(served[start..=end].to_vec())
                        .write_mode(WriteMode::Stall(Duration::from_millis(800))),
                    None => Response::new(416)
                        .header("Content-Range", format!("bytes */{}", served.len()))
                        .header("Content-Length", 0),
                },
                _ => Response::new(404),
            },
        );
    let config = HttpConfig {
        timeout: Duration::from_millis(250),
        connect_timeout: Duration::from_millis(250),
        max_read: MAX_READ,
    };
    let error = UrlPlayback::open_with_config(server.url("/slow.mp4?token=secret-token"), config)
        .unwrap_err();
    let text = error.to_string().to_lowercase();
    assert!(text.contains("timed out"), "{text}");
    assert!(!text.contains("secret-token"), "{text}");
    assert!(!text.contains("/slow"), "{text}");
}

#[test]
fn loops_1080p_http_with_duration_three_seconds_and_seeks() {
    let bytes = Arc::new(fs::read(fixture("h264_1080p_32s.mp4")).expect("read fixture"));
    let served = Arc::clone(&bytes);
    let server = Server::start(move |request| match request.path_only() {
        "/media.mp4" => serve_media(request, served.as_slice()),
        _ => Response::new(404),
    });

    let started = Instant::now();
    let mut playback = UrlPlayback::open(server.url("/media.mp4")).expect("open url");
    let duration = playback.duration_seconds().expect("duration");
    assert!((duration - 32.0).abs() < 0.5, "duration {duration}");

    let video = playback
        .tracks()
        .iter()
        .find(|track| matches!(track.kind, TrackKind::Video))
        .expect("video track");
    assert_eq!(video.width, Some(1920));
    assert_eq!(video.height, Some(1080));
    assert_eq!(video.codec, "h264");
    let audio = playback
        .tracks()
        .iter()
        .find(|track| matches!(track.kind, TrackKind::Audio))
        .expect("audio track");
    assert_eq!(audio.codec, "aac");

    let decoded = decode_until(&mut playback, 3.0);
    assert!(decoded.video >= 60, "only {} video frames", decoded.video);
    assert!(decoded.audio_blocks > 0, "no audio decoded");
    assert!(
        decoded.first_video.is_some_and(|pts| pts < 0.1),
        "first video {:?}",
        decoded.first_video
    );
    assert!(
        decoded.last_video.is_some_and(|pts| pts >= 2.9),
        "last video {:?}",
        decoded.last_video
    );

    let seek_30 = playback.seek(30.0).expect("seek 30");
    assert!(
        (29.9..30.5).contains(&seek_30.actual_seconds),
        "seek 30 landed at {}",
        seek_30.actual_seconds
    );
    let at_30 = next_video_pts(&mut playback).expect("video after seek 30");
    assert!(
        (29.9..31.0).contains(&at_30),
        "first video after seek 30 is {at_30}"
    );

    let seek_10 = playback.seek(10.0).expect("seek 10");
    assert!(
        (9.9..10.5).contains(&seek_10.actual_seconds),
        "seek 10 landed at {}",
        seek_10.actual_seconds
    );
    let at_10 = next_video_pts(&mut playback).expect("video after seek 10");
    assert!(
        (9.9..11.0).contains(&at_10),
        "first video after seek 10 is {at_10}"
    );

    let stats = playback.stats();
    assert_eq!(stats.decode_errors, 0);
    assert_eq!(stats.seek_errors, 0);
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(120), "took {elapsed:?}");
    eprintln!(
        "url playback: duration={duration:.3}s video={} audio_blocks={} audio_frames={} \
         seek30={:.3}s(actual) seek10={:.3}s(actual) errors={} seek_errors={} \
         elapsed={:.3}s requests={}",
        decoded.video,
        decoded.audio_blocks,
        decoded.audio_frames,
        seek_30.actual_seconds,
        seek_10.actual_seconds,
        stats.decode_errors,
        stats.seek_errors,
        elapsed.as_secs_f64(),
        server.request_count()
    );
}

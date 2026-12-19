//! End-to-end HTTP range playback: local TcpListener + real 1080p fixture.

mod support;

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use nova_media::{MediaError, Packet, VideoCodec, VideoDecoder};
use nova_url_playback::{
    HttpConfig, MediaOutput, SourceError, Track, TrackKind, UrlPlayback, UrlPlaybackError, MAX_READ,
};
use support::{range_from_request, Request, Response, Server, WriteMode};

fn init() {
    std::env::set_var("NOVA_MUTE", "1");
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name)
}

fn serve_media(request: &Request, bytes: &[u8]) -> Response {
    match request.method.as_str() {
        "HEAD" => Response::new(200)
            .header("Content-Length", bytes.len())
            .header("Accept-Ranges", "bytes")
            .header("ETag", "\"fixture-v1\""),
        "GET" => match range_from_request(request, bytes.len()) {
            Some((start, end)) => Response::new(206)
                .header(
                    "Content-Range",
                    format!("bytes {start}-{end}/{}", bytes.len()),
                )
                .header("Content-Length", end - start + 1)
                .header("ETag", "\"fixture-v1\"")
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
fn session_and_cancel_handle_are_send() {
    init();
    fn assert_send<T: Send>() {}
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send::<UrlPlayback>();
    assert_send_sync::<nova_url_playback::UrlCancelHandle>();
}

#[test]
fn rejects_non_http_schemes_zero_max_read_and_private_hosts_in_public_mode() {
    init();
    let scheme_err = UrlPlayback::open("file:///tmp/video.mp4").unwrap_err();
    assert!(
        matches!(
            scheme_err,
            UrlPlaybackError::Source(SourceError::UnsupportedScheme)
        ),
        "{scheme_err:?}"
    );

    let zero_cap_err = UrlPlayback::open_with_config(
        "https://example.com/video.mp4",
        HttpConfig {
            max_read: 0,
            ..HttpConfig::default()
        },
    )
    .unwrap_err();
    assert!(
        matches!(
            zero_cap_err,
            UrlPlaybackError::Source(SourceError::ReadTooLarge { max: 0 })
        ),
        "{zero_cap_err:?}"
    );

    let public_err = UrlPlayback::open_public("http://127.0.0.1:9/video.mp4").unwrap_err();
    assert!(
        matches!(
            public_err,
            UrlPlaybackError::Source(SourceError::Transport("private address"))
        ),
        "{public_err:?}"
    );
}

#[test]
fn follows_redirects_using_post_redirect_extension_hint_and_small_max_read() {
    init();
    let bytes = Arc::new(fs::read(fixture("h264_1080p_32s.mp4")).expect("read fixture"));
    let served = Arc::clone(&bytes);
    // Redirect from a misleading `.avi` URL to an extensionless stream and an `.mp4` path.
    let server = Server::start(move |request| match request.path_only() {
        "/legacy.avi" => Response::new(302).header("Location", "/stream?token=secret-token"),
        "/stream" => serve_media(request, served.as_slice()),
        _ => Response::new(404),
    });

    // Small `max_read` (4 KiB) verifies chunked demux reads never fail with `ReadTooLarge`.
    let small_cfg = HttpConfig {
        max_read: 4096,
        ..HttpConfig::default()
    };
    let mut playback =
        UrlPlayback::open_with_config(server.url("/legacy.avi?token=secret-token"), small_cfg)
            .expect("open via redirect with 4 KiB read cap");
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
fn cancel_handle_interrupts_blocked_read_and_preserves_source_error_type() {
    init();
    let bytes = Arc::new(fs::read(fixture("h264_1080p_32s.mp4")).expect("read fixture"));
    let served = Arc::clone(&bytes);
    let stall_reads = Arc::new(AtomicBool::new(false));
    let stall_flag = Arc::clone(&stall_reads);

    let server = Server::start(move |request| {
        if stall_flag.load(Ordering::SeqCst) && request.method == "GET" {
            if let Some((start, end)) = range_from_request(request, served.len()) {
                return Response::new(206)
                    .header(
                        "Content-Range",
                        format!("bytes {start}-{end}/{}", served.len()),
                    )
                    .header("Content-Length", end - start + 1)
                    .header("ETag", "\"fixture-v1\"")
                    .body(served[start..=end].to_vec())
                    .write_mode(WriteMode::Stall(Duration::from_secs(3)));
            }
        }
        serve_media(request, served.as_slice())
    });

    let mut playback = UrlPlayback::open(server.url("/media.mp4")).expect("open");
    let cancel = playback.cancel_handle();
    stall_reads.store(true, Ordering::SeqCst);

    let canceller = thread::spawn(move || {
        thread::sleep(Duration::from_millis(80));
        cancel.cancel();
    });

    // Exhaust any already-buffered bytes until a stalled range GET is interrupted.
    let mut err = None;
    for _ in 0..512 {
        match playback.next_output() {
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(e) => {
                err = Some(e);
                break;
            }
        }
    }
    canceller.join().expect("canceller thread");
    let err = err.expect("cancelled error");
    assert!(
        matches!(err, UrlPlaybackError::Source(SourceError::Cancelled)),
        "expected Source(Cancelled), got {err:?}"
    );
    assert_eq!(
        playback.stats().decode_errors,
        0,
        "transport cancellation must not increment decode_errors"
    );
    assert_eq!(playback.stats().source_errors, 1);
}

#[test]
fn etag_change_and_failed_seek_preserve_typed_source_error_and_prior_position() {
    init();
    let bytes = Arc::new(fs::read(fixture("h264_1080p_32s.mp4")).expect("read fixture"));
    let served = Arc::clone(&bytes);
    let swap_etag = Arc::new(AtomicBool::new(false));
    let fail_ranges = Arc::new(AtomicBool::new(false));
    let etag_flag = Arc::clone(&swap_etag);
    let fail_flag = Arc::clone(&fail_ranges);

    let server = Server::start(move |request| {
        if fail_flag.load(Ordering::SeqCst) {
            return Response::new(503);
        }
        let etag = if etag_flag.load(Ordering::SeqCst) {
            "\"fixture-v2-replaced\""
        } else {
            "\"fixture-v1\""
        };
        match request.method.as_str() {
            "HEAD" => Response::new(200)
                .header("Content-Length", served.len())
                .header("Accept-Ranges", "bytes")
                .header("ETag", etag),
            "GET" => match range_from_request(request, served.len()) {
                Some((start, end)) => Response::new(206)
                    .header(
                        "Content-Range",
                        format!("bytes {start}-{end}/{}", served.len()),
                    )
                    .header("Content-Length", end - start + 1)
                    .header("ETag", etag)
                    .body(served[start..=end].to_vec()),
                None => Response::new(416)
                    .header("Content-Range", format!("bytes */{}", served.len()))
                    .header("Content-Length", 0),
            },
            _ => Response::new(405),
        }
    });

    let mut playback = UrlPlayback::open(server.url("/media.mp4")).expect("open");
    let first_pts = next_video_pts(&mut playback).expect("initial video");
    assert!(first_pts < 0.2);

    // Transient 503 during seek must return Source(HttpStatus(503)) and preserve current playback!
    fail_ranges.store(true, Ordering::SeqCst);
    let seek_err = playback.seek(20.0).unwrap_err();
    assert!(
        matches!(
            seek_err,
            UrlPlaybackError::Source(SourceError::HttpStatus(503))
        ),
        "expected Source(HttpStatus(503)), got {seek_err:?}"
    );
    fail_ranges.store(false, Ordering::SeqCst);

    // Continuing playback after failed seek must stay near ~0s, not jump to 20s!
    let resumed_pts = next_video_pts(&mut playback).expect("resumed video after failed seek");
    assert!(
        resumed_pts < 1.0,
        "failed seek corrupted playback position to {resumed_pts}s"
    );

    // Now swap ETag to simulate same-length media replacement on the server.
    swap_etag.store(true, Ordering::SeqCst);
    let etag_err = playback.seek(10.0).unwrap_err();
    assert!(
        matches!(etag_err, UrlPlaybackError::Source(SourceError::FileChanged)),
        "expected Source(FileChanged) on ETag swap, got {etag_err:?}"
    );
}

#[test]
fn oversized_video_sps_dimensions_are_rejected_before_allocation() {
    init();
    // Craft an Annex-B H.264 SPS declaring pic_width_in_mbs_minus1 = 1023 (16384 px)
    // and pic_height_in_map_units_minus1 = 1023 (16384 px):
    // NAL header 0x67 (SPS), profile_idc=66 (Baseline), constraint=0x00, level=51,
    // seq_parameter_set_id=0 (ue: '1'), log2_max_frame_num_minus4=0 (ue: '1'),
    // pic_order_cnt_type=0 (ue: '1'), log2_max_pic_order_cnt_lsb_minus4=0 (ue: '1'),
    // max_num_ref_frames=1 (ue: '010'), gaps_in_frame_num_value_allowed_flag=0 ('0'),
    // pic_width_in_mbs_minus1=1023 (ue(1023): 10 zeros + '1' + 1024-1=0 -> 1023+1=1024='10000000000' => 21 bits: 0000000000_1_0000000000),
    // pic_height_in_map_units_minus1=1023 (21 bits: 0000000000_1_0000000000),
    // frame_mbs_only_flag=1 ('1'), direct_8x8_inference_flag=1 ('1'), frame_cropping_flag=0 ('0'), vui=0 ('0'), stop='1'.
    let mut bits = String::from("1111010000000000001000000000000000000001000000000011001");
    while !bits.len().is_multiple_of(8) {
        bits.push('0');
    }
    let mut annexb = vec![0x00, 0x00, 0x00, 0x01, 0x67, 66, 0x00, 51];
    for chunk in bits.as_bytes().chunks(8) {
        let s = std::str::from_utf8(chunk).unwrap();
        annexb.push(u8::from_str_radix(s, 2).unwrap());
    }

    let sps = nova_media::parse_h264_sps(&annexb).expect("valid crafted 16K SPS");
    assert_eq!((sps.width, sps.height), (Some(16384), Some(16384)));

    let mut dec = VideoDecoder::new(VideoCodec::H264, None).unwrap();
    let pkt = Packet {
        track_id: 1,
        pts: 0,
        duration: 1,
        data: annexb,
    };
    let err = dec.decode_video(&pkt).unwrap_err();
    assert!(
        matches!(err, MediaError::Unsupported(ref msg) if msg.contains("16384x16384")),
        "expected 8K safety cap error, got {err:?}"
    );
}

#[test]
fn redirect_loops_are_rejected_without_leaking_the_url() {
    init();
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
fn timeouts_are_reported_as_source_timeout_without_leaking_the_url() {
    init();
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
    assert!(
        matches!(error, UrlPlaybackError::Source(SourceError::Timeout)),
        "expected typed Source(Timeout), got {error:?}"
    );
    let text = error.to_string().to_lowercase();
    assert!(text.contains("timed out"), "{text}");
    assert!(!text.contains("secret-token"), "{text}");
    assert!(!text.contains("/slow"), "{text}");
}

#[test]
fn loops_1080p_http_with_duration_three_seconds_and_seeks() {
    init();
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
        (30.0 - 1e-4..30.5).contains(&seek_30.actual_seconds),
        "seek 30 landed at {}",
        seek_30.actual_seconds
    );
    let at_30 = next_video_pts(&mut playback).expect("video after seek 30");
    assert!(
        (30.0 - 1e-4..31.0).contains(&at_30),
        "first video after seek 30 is {at_30}"
    );

    // Non-frame-boundary seek (10.02s at 24fps lies between 10.000s and 10.0417s):
    // must never return an earlier frame before 10.02s!
    let seek_10 = playback.seek(10.02).expect("seek 10.02");
    assert!(
        (10.02 - 1e-4..10.5).contains(&seek_10.actual_seconds),
        "seek 10.02 landed before target at {}",
        seek_10.actual_seconds
    );
    let at_10 = next_video_pts(&mut playback).expect("video after seek 10.02");
    assert!(
        (10.02 - 1e-4..11.0).contains(&at_10),
        "first video after seek 10.02 is {at_10}"
    );

    let stats = playback.stats();
    assert_eq!(stats.decode_errors, 0);
    assert_eq!(stats.source_errors, 0);
    assert_eq!(stats.seek_errors, 0);
    assert!(
        stats.preroll_frames_discarded > 0,
        "seek preroll counter should record discarded preroll outputs"
    );
    let elapsed = started.elapsed();
    eprintln!(
        "url playback: duration={duration:.3}s video={} audio_blocks={} audio_frames={} \
         preroll_discarded={} seek30={:.3}s(actual) seek10.02={:.3}s(actual) errors={} \
         seek_errors={} elapsed={:.3}s requests={}",
        decoded.video,
        decoded.audio_blocks,
        decoded.audio_frames,
        stats.preroll_frames_discarded,
        seek_30.actual_seconds,
        seek_10.actual_seconds,
        stats.decode_errors,
        stats.seek_errors,
        elapsed.as_secs_f64(),
        server.request_count()
    );
}

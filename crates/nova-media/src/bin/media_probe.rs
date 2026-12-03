use nova_media::{MediaError, MediaFile, MediaOutput};
use std::path::Path;
use std::time::Instant;

const EPS: f64 = 1e-4;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!("usage: media_probe <file> [--seconds N | --frames N | --seek N]");
        std::process::exit(2);
    }
    let mut path: Option<String> = None;
    let mut seconds_limit: Option<f64> = None;
    let mut frames_limit: Option<usize> = None;
    let mut seek_seconds: Option<f64> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--seconds" => {
                i += 1;
                seconds_limit = Some(args[i].parse().expect("bad seconds"));
            }
            "--frames" => {
                i += 1;
                frames_limit = Some(args[i].parse().expect("bad frames"));
            }
            "--seek" => {
                i += 1;
                seek_seconds = Some(args[i].parse().expect("bad seek seconds"));
            }
            _ => {
                if path.is_none() {
                    path = Some(args[i].clone());
                }
            }
        }
        i += 1;
    }
    let path = path.expect("missing file");
    let start = Instant::now();
    let mut media = MediaFile::open(&path).expect("open failed");

    // Never log a full path.
    println!(
        "file: {}",
        Path::new(&path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("<file>")
    );
    for t in media.tracks() {
        println!(
            "track {} {:?} codec={} lang={:?} {}x{} sr={:?} ch={:?} tb={:?} format={:?}",
            t.id,
            t.kind,
            t.codec,
            t.language,
            t.width.unwrap_or(0),
            t.height.unwrap_or(0),
            t.sample_rate,
            t.channels,
            t.time_base,
            t.bitstream_format
        );
    }

    if let Some(target) = seek_seconds {
        let outcome = media.seek(target).expect("seek failed");
        println!("seek_target_sec: {:.3}", outcome.target_seconds);
        println!("seek_actual_sec: {:.3}", outcome.actual_seconds);
        println!("seek_exact: {}", outcome.exact);
        println!("seek_track_id: {}", outcome.track_id);
        println!("seek_packets_discarded: {}", outcome.packets_discarded);
        println!("seek_packets_after_seek: {}", outcome.packets_after_seek);
        println!(
            "preroll_frames_discarded: {}",
            outcome.preroll_frames_discarded
        );
        println!(
            "seek_first_video_pts: {}",
            outcome
                .first_video_pts
                .map(|p| p.to_string())
                .unwrap_or_else(|| "none".into())
        );
        println!(
            "seek_first_audio_pts: {}",
            outcome
                .first_audio_pts
                .map(|p| p.to_string())
                .unwrap_or_else(|| "none".into())
        );
    }

    let mut video_frames = 0usize;
    let mut audio_blocks = 0usize;
    let mut audio_frames = 0usize;
    let mut decode_errors = 0usize;
    let mut first_video_pts: Option<f64> = None;
    let mut first_audio_pts: Option<f64> = None;
    let mut pre_seek_frames = 0usize;
    let mut stopped_by_limit = false;

    loop {
        let output = match media.next_output() {
            Ok(Some(o)) => o,
            Ok(None) => break,
            Err(MediaError::ContainerFatal(e)) => {
                eprintln!("fatal demux error: {e}");
                break;
            }
            Err(e) => {
                decode_errors += 1;
                if decode_errors <= 20 {
                    eprintln!("skip decode error #{decode_errors}: {e}");
                }
                if decode_errors > 64 {
                    eprintln!("too many consecutive errors; aborting");
                    break;
                }
                continue;
            }
        };
        let pts_seconds = output_pts_seconds(&output, &media);
        match &output {
            MediaOutput::Video(_) => {
                video_frames += 1;
                if first_video_pts.is_none() {
                    first_video_pts = Some(pts_seconds);
                }
            }
            MediaOutput::Audio(block) => {
                audio_blocks += 1;
                audio_frames += block.frames;
                if first_audio_pts.is_none() {
                    first_audio_pts = Some(pts_seconds);
                }
            }
        }
        // A frame that starts just before the target but overlaps it is the
        // first decodable output, not a pre-seek frame.
        if seek_seconds.is_some_and(|target| output_end_seconds(&output, &media) <= target + EPS) {
            pre_seek_frames += 1;
        }
        if let Some(limit) = seconds_limit {
            if pts_seconds >= limit {
                stopped_by_limit = true;
                break;
            }
        }
        if let Some(limit) = frames_limit {
            if video_frames >= limit {
                stopped_by_limit = true;
                break;
            }
        }
    }

    for output in media.decoder_flush() {
        if let MediaOutput::Video(_) = output {
            video_frames += 1;
        }
    }

    let elapsed = start.elapsed();
    let fps = if elapsed.as_secs_f64() > 0.0 {
        video_frames as f64 / elapsed.as_secs_f64()
    } else {
        0.0
    };
    if let Some(pts) = first_video_pts {
        println!("first_video_pts: {pts:.3}");
    }
    if let Some(pts) = first_audio_pts {
        println!("first_audio_pts: {pts:.3}");
    }
    if seek_seconds.is_some() {
        println!("pre_seek_frames: {pre_seek_frames}");
    }
    println!("video_frames: {video_frames}");
    println!("audio_blocks: {audio_blocks}");
    println!("audio_frames: {audio_frames}");
    println!("decode_errors: {decode_errors}");
    println!("errors: {decode_errors}");
    println!("elapsed_sec: {:.3}", elapsed.as_secs_f64());
    println!("fps: {:.2}", fps);
    if stopped_by_limit {
        println!("stopped_by_limit: true");
    }
    if decode_errors > 0 || pre_seek_frames > 0 {
        std::process::exit(1);
    }
}

fn output_end_seconds(output: &MediaOutput, media: &MediaFile) -> f64 {
    let track = media
        .tracks()
        .iter()
        .find(|t| t.id == output.track_id())
        .unwrap();
    let (n, d) = track.time_base.unwrap();
    let tick = n as f64 / d as f64;
    match output {
        MediaOutput::Video(frame) => (frame.pts + frame.duration.max(1) as i64) as f64 * tick,
        MediaOutput::Audio(block) => {
            block.pts as f64 * tick + block.frames as f64 / block.sample_rate.max(1) as f64
        }
    }
}

fn output_pts_seconds(output: &MediaOutput, media: &MediaFile) -> f64 {
    let track = media
        .tracks()
        .iter()
        .find(|t| t.id == output.track_id())
        .unwrap();
    let (n, d) = track.time_base.unwrap();
    output.pts() as f64 * (n as f64) / (d as f64)
}

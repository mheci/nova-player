#![forbid(unsafe_code)]
//! Manual headless probe: decode a local file, play it, render every selected
//! frame, optionally seek and report pacing/error counters.

use nova_e2e::{run_probe, ProbeOptions, REFRESH_HZ};
use std::path::Path;
use std::time::Instant;

fn usage() -> &'static str {
    "usage: e2e_probe <file> [options]\n\
     \n\
     Options:\n\
       --seconds N     playback window before seeks (default 3)\n\
       --refresh HZ    renderer refresh handed to the core (default 240)\n\
       --seek N        seek and play after the initial window (repeatable)\n\
     \n\
     Set NOVA_MUTE=1; playback uses the explicit headless path either way."
}

fn parse<T: std::str::FromStr>(value: &str, name: &str) -> Result<T, String> {
    value
        .parse()
        .map_err(|_| format!("invalid {name} value: {value}"))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let mut path = None;
    let mut options = ProbeOptions {
        refresh_hz: REFRESH_HZ,
        ..ProbeOptions::default()
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--seconds" => {
                let value = args.next().ok_or("--seconds needs a value")?;
                options.seconds = parse(&value, "seconds")?;
            }
            "--refresh" => {
                let value = args.next().ok_or("--refresh needs a value")?;
                options.refresh_hz = parse(&value, "refresh")?;
            }
            "--seek" => {
                let value = args.next().ok_or("--seek needs a value")?;
                options.seeks.push(parse(&value, "seek")?);
            }
            "--help" | "-h" => {
                println!("{}", usage());
                return Ok(());
            }
            other if path.is_none() => path = Some(other.to_owned()),
            other => return Err(format!("unknown argument: {other}\n\n{}", usage()).into()),
        }
    }
    let path = match path {
        Some(path) => path,
        None => {
            eprintln!("{}", usage());
            std::process::exit(2);
        }
    };
    let name = Path::new(&path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("<file>");

    let started = Instant::now();
    let report = run_probe(&path, &options)?;
    let elapsed = started.elapsed().as_secs_f64();
    println!("file: {name}");
    println!(
        "headless: true  refresh: {:.0} Hz  loop_wall: {:.3}s  media_time: {:.3}s  drift: {:+.1}ms  eof: {}  elapsed: {:.3}s",
        options.refresh_hz,
        report.loop_wall,
        report.media_time,
        report.drift_ms,
        report.eof,
        elapsed
    );
    println!(
        "video: decoded={}  audio: blocks={} frames={}",
        report.video_frames, report.audio_blocks, report.audio_frames
    );
    println!(
        "core: pushed={} accepted={} selected={} superseded={} late={} rejected={} queued={} bytes={}",
        report.video.pushed,
        report.video.accepted,
        report.video.selected,
        report.video.superseded,
        report.video.late,
        report.video.rejected,
        report.queued,
        report.queued_bytes
    );
    println!(
        "render: selected={} rendered={} readbacks={} pixel_checks={} present={} wait={} drop={} frame={}x{} rgba_len={}",
        report.selected_frames,
        report.rendered_frames,
        report.readbacks,
        report.pixel_checks,
        report.present,
        report.wait,
        report.decision_drops,
        report.width,
        report.height,
        report.rgba_len
    );
    println!(
        "pacing: selected interval p50={:.1}ms p99={:.1}ms  audio_gap_frames={}",
        report.p50_ms, report.p99_ms, report.audio_gap_frames
    );
    println!(
        "media errors: demux={} fatal={} seek={} queue_full={} dropped_video={} dropped_audio={} last={:?}",
        report.media.demux_errors,
        report.media.fatal_errors,
        report.media.seek_errors,
        report.media.queue_full,
        report.media.dropped_video_frames,
        report.media.dropped_audio_blocks,
        report.last_error
    );
    for seek in &report.seeks {
        println!(
            "seek: target={:.3} actual={:.3} exact={} first_video={} first_audio={} preroll={} gen={}->{} queue_cleared={} pre_seek={} selected={} rendered={} late={} superseded={} wall={:.3}s p50={:.1}ms p99={:.1}ms",
            seek.target,
            seek.actual,
            seek.exact,
            fmt_opt(seek.first_video_pts),
            fmt_opt(seek.first_audio_pts),
            seek.preroll_frames,
            seek.generation_before,
            seek.generation_after,
            seek.queue_cleared,
            seek.pre_seek_frames,
            seek.selected,
            seek.rendered,
            seek.late,
            seek.superseded,
            seek.post_wall,
            seek.p50_ms,
            seek.p99_ms
        );
    }
    println!("errors: {}", report.errors);

    if report.errors > 0
        || report.selected_frames == 0
        || report.rendered_frames != report.selected_frames
        || report.rgba_len == 0
    {
        std::process::exit(1);
    }
    Ok(())
}

fn fmt_opt(value: Option<f64>) -> String {
    value
        .map(|value| format!("{value:.3}"))
        .unwrap_or_else(|| "none".into())
}

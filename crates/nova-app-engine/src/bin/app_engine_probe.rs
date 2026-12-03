//! Release probe for the app-facing engine. No window, display or audio device:
//! `NOVA_MUTE=1` is set before opening the player.

use nova_app_engine::{Command, Config, Event, RustPlayer};
use std::env;
use std::process::Command as ProcessCommand;
use std::time::{Duration, Instant};

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        eprintln!(
            "usage: app_engine_probe <file> [--seconds N] [--refresh N] [--capacity N] [--speed N] [--paused]"
        );
        std::process::exit(2);
    }
    let path = args[1].clone();
    let mut seconds = 3.0f64;
    let mut refresh = 60u32;
    let mut capacity = 3usize;
    let mut speed = 1.0f64;
    let mut start_paused = false;
    let mut index = 2;
    while index < args.len() {
        match args[index].as_str() {
            "--seconds" => {
                index += 1;
                seconds = args[index].parse().expect("bad --seconds");
            }
            "--refresh" => {
                index += 1;
                refresh = args[index].parse().expect("bad --refresh");
            }
            "--capacity" => {
                index += 1;
                capacity = args[index].parse().expect("bad --capacity");
            }
            "--speed" => {
                index += 1;
                speed = args[index].parse().expect("bad --speed");
            }
            "--paused" => start_paused = true,
            other => {
                eprintln!("unknown argument: {other}");
                std::process::exit(2);
            }
        }
        index += 1;
    }
    if env::var_os("NOVA_MUTE").is_none() {
        env::set_var("NOVA_MUTE", "1");
    }

    let player = match RustPlayer::open(
        &path,
        Config {
            refresh_hz: refresh,
            frame_capacity: capacity,
            start_paused,
            ..Config::default()
        },
    ) {
        Ok(player) => player,
        Err(error) => {
            eprintln!("open failed: {error}");
            std::process::exit(1);
        }
    };
    if (speed - 1.0).abs() > 1e-9 {
        player.commands().send(Command::SetSpeed(speed)).unwrap();
    }
    let started = Instant::now();
    if start_paused {
        player.commands().send(Command::Play).unwrap();
    }
    let deadline = Duration::from_secs_f64(seconds.max(0.0));
    let mut frames = 0u64;
    let mut bad_lengths = 0u64;
    let mut ended = false;
    let mut ended_at = None;
    let mut errors = Vec::new();
    let mut positions = Vec::new();
    let mut duration_event = None;
    let mut track_count = 0usize;

    while (started.elapsed() < deadline || !ended)
        && started.elapsed() < deadline + Duration::from_secs(1)
    {
        while let Ok(event) = player.events().try_recv() {
            match event {
                Event::Ended(_) => {
                    ended = true;
                    if ended_at.is_none() {
                        ended_at = Some(started.elapsed());
                    }
                }
                Event::Error(error) => errors.push(error.to_string()),
                Event::Position(seconds, _) => positions.push((started.elapsed(), seconds)),
                Event::Duration(seconds) => duration_event = Some(seconds),
                Event::Tracks(tracks) => track_count = tracks.len(),
                Event::Chapters(_) => {}
                Event::State(_) => {}
            }
        }
        if let Ok(frame) = player.frames().recv_timeout(Duration::from_millis(20)) {
            if frame.bgra.len() != frame.width as usize * frame.height as usize * 4 {
                bad_lengths += 1;
            }
            frames += 1;
            player.frames().recycle(frame);
        }
    }

    let elapsed = ended_at.unwrap_or_else(|| started.elapsed());
    let stats = player.stats();
    let timing = player.timing();
    let rss = rss_bytes();
    let fps = if elapsed.as_secs_f64() > 0.0 {
        frames as f64 / elapsed.as_secs_f64()
    } else {
        0.0
    };
    println!("file: {path}");
    println!(
        "run: wall {:.3}s  speed {speed}x  refresh {refresh}Hz  capacity {capacity}  headless {}  tracks {track_count}  duration {:?}",
        elapsed.as_secs_f64(),
        player.is_headless(),
        duration_event
    );
    println!("frames: {frames}  fps {fps:.2}  bad_lengths {bad_lengths}  ended {ended}");
    println!(
        "stats: sent {}  dropped {}  errors {}  video pushed/selected/late/superseded {}/{}/{}/{}",
        stats.frames_sent,
        stats.frames_dropped,
        stats.errors,
        stats.video_pushed,
        stats.video_selected,
        stats.video_late,
        stats.video_superseded
    );
    println!(
        "ended_media: {:.3}s  media video/dropped/queue_full {}/{}/{}",
        stats.ended_media,
        stats.media_video_frames,
        stats.media_dropped_video,
        stats.media_queue_full
    );
    println!(
        "audio: underruns {}  overruns {}  resyncs {}",
        stats.audio_underruns, stats.audio_overruns, stats.audio_resyncs
    );
    println!(
        "decode+render: p50 {}us  p99 {}us  samples {}",
        timing.p50_us, timing.p99_us, timing.samples
    );
    println!(
        "rss: {} KiB",
        rss.map_or("unknown".into(), |bytes| (bytes / 1024).to_string())
    );
    println!(
        "events: errors {}  first_position {:?}  last_position {:?}",
        errors.len(),
        positions
            .first()
            .map(|(at, position)| (at.as_secs_f64(), *position)),
        positions
            .last()
            .map(|(at, position)| (at.as_secs_f64(), *position))
    );
    for error in errors {
        eprintln!("error: {error}");
    }
    player.shutdown();
    if stats.errors > 0 || bad_lengths > 0 {
        std::process::exit(1);
    }
}

#[cfg(windows)]
fn rss_bytes() -> Option<u64> {
    let output = ProcessCommand::new("powershell")
        .args([
            "-NoProfile",
            "-Command",
            "(Get-Process -Id $PID).WorkingSet64",
        ])
        .output()
        .ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    text.trim().parse::<u64>().ok()
}

#[cfg(not(windows))]
fn rss_bytes() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages = text.split_whitespace().nth(1)?.parse::<u64>().ok()?;
    pages.checked_mul(4096)
}

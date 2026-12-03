use nova_playback::{AudioSource, PlaybackCommand, PlaybackCore, SineSource};
use std::env;
use std::thread;
use std::time::Duration;

fn secs(name: &str, default: u64) -> u64 {
    env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

fn main() {
    let duration = Duration::from_secs(secs("NOVA_DURATION_SECS", 3));
    let speed: f64 = env::var("NOVA_SPEED")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(1.0);

    let source = || Box::new(SineSource::new(48_000, 2, 440.0)) as Box<dyn AudioSource>;
    let mut core = match PlaybackCore::new(source()) {
        Ok(core) => core,
        Err(error) => {
            eprintln!("audio open failed: {error}; falling back to headless");
            match PlaybackCore::headless(source()) {
                Ok(core) => core,
                Err(error) => {
                    eprintln!("headless failed: {error}");
                    return;
                }
            }
        }
    };

    println!(
        "device: {}  sample_rate: {}  channels: {}  headless: {}  speed: {}",
        core.device_name(),
        core.sample_rate(),
        core.channels(),
        core.is_headless(),
        speed,
    );
    if speed != 1.0 {
        println!(
            "set_speed events: {:?}",
            core.command(PlaybackCommand::SetSpeed(speed))
        );
    }

    let report = match core.run_for(duration) {
        Ok(report) => report,
        Err(error) => {
            eprintln!("playback failed: {error}");
            return;
        }
    };
    println!(
        "run: media_time: {:.3}s  played_frames: {}  resyncs: {}  state: {:?}",
        report.media_time,
        report.played_frames,
        report.resyncs,
        core.state(),
    );
    match report.counters {
        Some(counters) => println!(
            "counters: underruns: {}  overruns: {}  resyncs: {}",
            counters.underruns, counters.overruns, counters.resyncs
        ),
        None => println!("counters: n/a (headless, no device consumer)"),
    }
    if !report.events.is_empty() {
        println!("run events: {:?}", report.events);
    }

    let pause_events = core.command(PlaybackCommand::Pause);
    let paused_at = core.media_time();
    thread::sleep(Duration::from_millis(200));
    let still_at = core.media_time();
    println!(
        "pause: events: {:?}  frozen: {}  media: {:.3}s -> {:.3}s",
        pause_events,
        (still_at - paused_at).abs() < 1e-9,
        paused_at,
        still_at,
    );

    let resume_events = core.command(PlaybackCommand::Play);
    let resumed = core.run_for(Duration::from_millis(300)).unwrap();
    println!(
        "resume: events: {:?}  media: {:.3}s -> {:.3}s (advanced {:.3}s)",
        resume_events,
        still_at,
        resumed.media_time,
        resumed.media_time - still_at,
    );

    let old_generation = core.seek_generation();
    let epoch_before = core.clock().audio_epoch();
    let seek_events = core.command(PlaybackCommand::Seek(1.0));
    println!(
        "seek: target: 1.000s  events: {:?}  media: {:.3}s  epoch: {} -> {}  played_samples: {}",
        seek_events,
        core.media_time(),
        epoch_before,
        core.clock().audio_epoch(),
        core.clock().played_samples(),
    );

    let after_seek = core.media_time();
    let stale_events = core.command(PlaybackCommand::CompleteSeek(old_generation));
    println!(
        "stale seek completion: events: {:?}  unchanged: {}",
        stale_events,
        (core.media_time() - after_seek).abs() < 1e-9,
    );

    let post_seek = core.run_for(Duration::from_millis(300)).unwrap();
    println!(
        "post-seek run: media: {:.3}s -> {:.3}s",
        after_seek, post_seek.media_time
    );
}

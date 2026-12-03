use nova_playback::{AudioSource, PlaybackCommand, PlaybackCore, PlaybackEvent, SineSource};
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
    let refresh_hz: f64 = env::var("NOVA_REFRESH_HZ")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(60.0);
    if !refresh_hz.is_finite() || refresh_hz <= 0.0 {
        eprintln!("invalid NOVA_REFRESH_HZ: {refresh_hz}");
        return;
    }
    let refresh_period = Duration::from_secs_f64(1.0 / refresh_hz);

    let source = || Box::new(SineSource::new(48_000, 2, 440.0)) as Box<dyn AudioSource>;
    let mut core = match PlaybackCore::new(source(), refresh_period) {
        Ok(core) => core,
        Err(error) => {
            eprintln!("audio open failed: {error}; falling back to headless");
            match PlaybackCore::headless(source(), refresh_period) {
                Ok(core) => core,
                Err(error) => {
                    eprintln!("headless failed: {error}");
                    return;
                }
            }
        }
    };

    println!(
        "device: {}  sample_rate: {}  channels: {}  headless: {}  speed: {}  refresh: {} Hz",
        core.device_name(),
        core.sample_rate(),
        core.channels(),
        core.is_headless(),
        speed,
        refresh_hz,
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
        "run: media_time: {:.3}s  played_frames: {}  prefill_frames: {}  written_frames: {}  resyncs: {}  eof: {}  state: {:?}",
        report.media_time,
        report.played_frames,
        report.prefill_frames,
        report.written_frames,
        report.resyncs,
        report.eof,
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
        "pause: events: {:?}  frozen: {}  audible: {}  media: {:.3}s -> {:.3}s",
        pause_events,
        (still_at - paused_at).abs() < 1e-9,
        core.is_playing(),
        paused_at,
        still_at,
    );

    let resume_events = core.command(PlaybackCommand::Play);
    let resumed = core.run_for(Duration::from_millis(300)).unwrap();
    println!(
        "resume: events: {:?}  media: {:.3}s -> {:.3}s (advanced {:.3}s)  ring_available: {}",
        resume_events,
        still_at,
        resumed.media_time,
        resumed.media_time - still_at,
        core.ring_available(),
    );

    let old_generation = core.seek_generation();
    let epoch_before = core.clock().audio_epoch();
    let seek_events = core.command(PlaybackCommand::Seek(1.0));
    let generation = seek_events
        .iter()
        .find_map(|event| match event {
            PlaybackEvent::SeekRequested(_, generation) => Some(*generation),
            _ => None,
        })
        .unwrap_or(0);
    println!(
        "seek: requested: {:?}  state: {:?}  media: {:.3}s",
        seek_events,
        core.state(),
        core.media_time(),
    );
    let stale_events = core.command(PlaybackCommand::CompleteSeek(old_generation));
    println!(
        "stale seek completion: events: {:?}  still seeking: {}",
        stale_events,
        core.state() == nova_playback::PlaybackState::Seeking,
    );

    let completed = core.command(PlaybackCommand::CompleteSeek(generation));
    println!(
        "seek completed: events: {:?}  state: {:?}  media: {:.3}s  epoch: {} -> {}  played_samples: {}  ring_available: {}",
        completed,
        core.state(),
        core.media_time(),
        epoch_before,
        core.clock().audio_epoch(),
        core.clock().played_samples(),
        core.ring_available(),
    );

    let after_seek = core.media_time();
    let post_seek = core.run_for(Duration::from_millis(300)).unwrap();
    println!(
        "post-seek run: media: {:.3}s -> {:.3}s  underruns/overruns: {:?}",
        after_seek, post_seek.media_time, post_seek.counters,
    );
}

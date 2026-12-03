//! Real-file checks for the app-facing engine. Headless: `NOVA_MUTE=1`, no
//! window, no display, no FFmpeg/mpv at runtime.
//!
//! Timing checks run in debug too, with a relaxed tolerance; release tightens
//! them to the 2% wall-versus-duration gate.

use nova_app_engine::{Command, Config, Event, RustPlayer};
use std::path::{Path, PathBuf};
use std::sync::Once;
use std::time::{Duration, Instant};

fn mute() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| std::env::set_var("NOVA_MUTE", "1"));
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name)
}

fn open(path: &Path, config: Config) -> RustPlayer {
    mute();
    RustPlayer::open(path, config).expect("open failed")
}

#[derive(Default)]
struct Events {
    positions: Vec<f64>,
    errors: Vec<String>,
    ended: bool,
    durations: Vec<f64>,
    tracks: usize,
}

fn drain_events(player: &RustPlayer, out: &mut Events) {
    while let Ok(event) = player.events().try_recv() {
        match event {
            Event::Error(error) => out.errors.push(error.to_string()),
            Event::Position(position) => out.positions.push(position),
            Event::Ended => out.ended = true,
            Event::Duration(seconds) => out.durations.push(seconds),
            Event::Tracks(tracks) => out.tracks = tracks.len(),
            Event::State(_) => {}
        }
    }
}

/// Play until `Ended` or a hard guard, recycling every received frame.
fn play_to_end(player: &RustPlayer, guard: Duration) -> (Duration, u64, Events) {
    let started = Instant::now();
    let mut events = Events::default();
    let mut frames = 0u64;
    while started.elapsed() < guard && !events.ended {
        drain_events(player, &mut events);
        if let Ok(frame) = player.frames().recv_timeout(Duration::from_millis(10)) {
            assert_eq!(
                frame.bgra.len(),
                frame.width as usize * frame.height as usize * 4
            );
            frames += 1;
            player.frames().recycle(frame);
        }
    }
    drain_events(player, &mut events);
    (started.elapsed(), frames, events)
}

fn config(refresh_hz: u32) -> Config {
    Config {
        refresh_hz,
        frame_capacity: 3,
        start_paused: false,
    }
}

#[test]
fn wall_pacing_matches_3s_fixture_at_60_180_240_hz() {
    for refresh in [60, 180, 240] {
        let player = open(&fixture("h264_aac_720p_3s.mp4"), config(refresh));
        let (wall, frames, events) = play_to_end(&player, Duration::from_secs(6));
        let tolerance = if cfg!(debug_assertions) { 0.20 } else { 0.02 };
        let drift = (wall.as_secs_f64() - 3.0).abs() / 3.0;
        println!(
            "3s {refresh}Hz: wall {wall:?} frames {frames} drift {drift:.3} errors {:?}",
            events.errors
        );
        assert!(events.ended, "no Ended event at {refresh}Hz");
        assert!(drift <= tolerance, "wall drift {drift:.3} at {refresh}Hz");
        assert!(
            events.errors.is_empty(),
            "errors at {refresh}Hz: {:?}",
            events.errors
        );
        if cfg!(debug_assertions) {
            assert!(frames > 0, "no frames at {refresh}Hz");
        } else {
            assert!(
                (60..=80).contains(&frames),
                "expected ~72 frames at 24 fps, got {frames}"
            );
        }
    }
}

#[test]
fn wall_pacing_matches_10s_fixture_at_60_180_240_hz() {
    for refresh in [60, 180, 240] {
        let player = open(&fixture("h264_aac_720p_10s.mp4"), config(refresh));
        let (wall, frames, events) = play_to_end(&player, Duration::from_secs(15));
        let tolerance = if cfg!(debug_assertions) { 0.20 } else { 0.02 };
        let drift = (wall.as_secs_f64() - 10.0).abs() / 10.0;
        println!(
            "10s {refresh}Hz: wall {wall:?} frames {frames} drift {drift:.3} errors {:?}",
            events.errors
        );
        assert!(events.ended, "no Ended event at {refresh}Hz");
        assert!(drift <= tolerance, "wall drift {drift:.3} at {refresh}Hz");
        assert!(
            events.errors.is_empty(),
            "errors at {refresh}Hz: {:?}",
            events.errors
        );
        if cfg!(debug_assertions) {
            assert!(frames > 0, "no frames at {refresh}Hz");
        } else {
            assert!(
                (215..=265).contains(&frames),
                "expected ~240 frames at 24 fps, got {frames}"
            );
        }
    }
}

#[test]
fn pause_freezes_position_seek_rebases_speed_is_rejected_and_controls_apply() {
    let player = open(&fixture("h264_aac_720p_3s.mp4"), config(60));
    let mut events = Events::default();
    std::thread::sleep(Duration::from_millis(150));

    player.commands().send(Command::Pause).unwrap();
    std::thread::sleep(Duration::from_millis(120));
    let before = {
        drain_events(&player, &mut events);
        *events.positions.last().expect("no position")
    };
    std::thread::sleep(Duration::from_millis(250));
    let after = {
        drain_events(&player, &mut events);
        *events.positions.last().expect("no position")
    };
    assert!(
        (after - before).abs() <= 0.02,
        "position moved while paused: {before} -> {after}"
    );

    player.commands().send(Command::Seek(1.0)).unwrap();
    let mut seeked = before;
    let seek_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < seek_deadline {
        std::thread::sleep(Duration::from_millis(50));
        drain_events(&player, &mut events);
        if events
            .positions
            .last()
            .is_some_and(|position| (position - 1.0).abs() <= 0.15)
        {
            seeked = *events.positions.last().unwrap();
            break;
        }
    }
    assert!(
        (seeked - 1.0).abs() <= 0.15,
        "seek did not rebase to 1 s: {seeked}"
    );

    player.commands().send(Command::Play).unwrap();
    player.commands().send(Command::SetSpeed(2.0)).unwrap();
    player.commands().send(Command::SetVolume(0.3)).unwrap();
    player.commands().send(Command::SetMute(true)).unwrap();
    let started = Instant::now();
    loop {
        std::thread::sleep(Duration::from_millis(50));
        drain_events(&player, &mut events);
        let rejected = events
            .errors
            .iter()
            .any(|error| error.contains("tempo change is not supported"));
        let advanced = events.positions.last().copied().unwrap_or(seeked) - seeked;
        if rejected && advanced >= 0.3 {
            break;
        }
        if started.elapsed() >= Duration::from_secs(3) {
            break;
        }
    }
    let elapsed = started.elapsed().as_secs_f64();
    let advance = events.positions.last().copied().unwrap_or(seeked) - seeked;
    assert!(
        events
            .errors
            .iter()
            .any(|error| error.contains("tempo change is not supported")),
        "speed change must be rejected explicitly: {:?}",
        events.errors
    );
    assert!(
        (advance - elapsed).abs() <= 0.25,
        "audio/clock desync: media advanced {advance:.3}s in {elapsed:.3}s wall"
    );
    assert_eq!(
        events.errors.len(),
        1,
        "unexpected errors: {:?}",
        events.errors
    );
}

#[test]
fn slow_consumer_drops_frames_instead_of_growing_the_queue() {
    let player = open(&fixture("h264_aac_720p_3s.mp4"), config(60));
    std::thread::sleep(Duration::from_millis(900));
    let mut received = 0u64;
    while player.frames().try_recv().is_ok() {
        received += 1;
    }
    let stats = player.stats();
    println!("received={received} stats={stats:?}");
    assert!(stats.frames_dropped > 0, "no frames were dropped");
    assert!(
        stats.frames_sent >= received,
        "sent {} but received {}",
        stats.frames_sent,
        received
    );
}

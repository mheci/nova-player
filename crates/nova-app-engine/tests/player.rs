//! Real-file checks for the app-facing engine. Headless: `NOVA_MUTE=1`, no
//! window, no display, no FFmpeg/mpv at runtime.

use nova_app_engine::{Command, Config, Event, RustPlayer};
use std::path::PathBuf;
use std::sync::Once;
use std::time::{Duration, Instant};

fn mute() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| std::env::set_var("NOVA_MUTE", "1"));
}

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/h264_aac_720p_3s.mp4")
}

fn open(config: Config) -> Option<RustPlayer> {
    if cfg!(debug_assertions) {
        eprintln!("SKIP: real-time 720p decode+readback needs a release build");
        return None;
    }
    mute();
    Some(RustPlayer::open(fixture(), config).expect("open failed"))
}

fn drain_events(player: &RustPlayer, errors: &mut Vec<String>) -> (Vec<f64>, bool) {
    let mut positions = Vec::new();
    let mut ended = false;
    while let Ok(event) = player.events().try_recv() {
        match event {
            Event::Error(error) => errors.push(error.to_string()),
            Event::Position(position) => positions.push(position),
            Event::Ended => ended = true,
            _ => {}
        }
    }
    (positions, ended)
}

#[test]
fn plays_three_seconds_of_720p_bgra_and_ends() {
    let Some(player) = open(Config::default()) else {
        return;
    };
    let started = Instant::now();
    let mut frames = 0u64;
    let mut errors = Vec::new();
    let mut ended = false;

    while started.elapsed() < Duration::from_secs(5) && !ended {
        ended |= drain_events(&player, &mut errors).1;
        if let Ok(frame) = player.frames().recv_timeout(Duration::from_millis(20)) {
            assert_eq!(frame.width, 1280);
            assert_eq!(frame.height, 720);
            assert_eq!(frame.bgra.len(), 1280 * 720 * 4);
            frames += 1;
            player.frames().recycle(frame);
        }
    }

    println!(
        "frames={frames} stats={:?} timing={:?} ended={ended}",
        player.stats(),
        player.timing()
    );
    assert!(frames >= 60, "only {frames} BGRA frames in 3 seconds");
    assert!(ended, "no Ended event before the 5-second guard");
    assert!(errors.is_empty(), "unexpected errors: {errors:?}");
    assert_eq!(player.stats().errors, 0);
}

#[test]
fn pause_freezes_position_seek_rebases_and_controls_apply() {
    let Some(player) = open(Config::default()) else {
        return;
    };
    let mut errors = Vec::new();
    std::thread::sleep(Duration::from_millis(150));

    player.commands().send(Command::Pause).unwrap();
    std::thread::sleep(Duration::from_millis(120));
    let before = drain_events(&player, &mut errors)
        .0
        .pop()
        .expect("no position");
    std::thread::sleep(Duration::from_millis(250));
    let after = drain_events(&player, &mut errors)
        .0
        .pop()
        .expect("no position");
    assert!(
        (after - before).abs() <= 0.02,
        "position moved while paused: {before} -> {after}"
    );

    player.commands().send(Command::Seek(1.0)).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let seeked = drain_events(&player, &mut errors)
        .0
        .pop()
        .expect("no position");
    assert!(
        (seeked - 1.0).abs() <= 0.15,
        "seek did not rebase to 1 s: {seeked}"
    );

    player.commands().send(Command::Play).unwrap();
    player.commands().send(Command::SetSpeed(2.0)).unwrap();
    player.commands().send(Command::SetVolume(0.3)).unwrap();
    player.commands().send(Command::SetMute(true)).unwrap();
    std::thread::sleep(Duration::from_millis(400));
    let _ = drain_events(&player, &mut errors);
    assert!(errors.is_empty(), "unexpected errors: {errors:?}");
}

#[test]
fn slow_consumer_drops_frames_instead_of_growing_the_queue() {
    let Some(player) = open(Config {
        frame_capacity: 3,
        refresh_hz: 60,
        start_paused: false,
    }) else {
        return;
    };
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
    assert_eq!(stats.errors, 0);
}

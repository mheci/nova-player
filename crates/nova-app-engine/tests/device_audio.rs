//! Real-device 30 s app-engine audio run. Gated by `NOVA_AUDIO_DEVICE_TEST=1`.
//!
//! Uses the committed 32 s H.264/AAC fixture with video disabled, so no frame
//! is converted or rendered: this checks the Worker + media decoder + device
//! audio-master clock only. It pauses, resumes and seeks inside the 30 s window
//! and asserts there are no device underruns or errors.

use nova_app_engine::{Command, Config, Event, RustPlayer};
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn enabled() -> bool {
    std::env::var("NOVA_AUDIO_DEVICE_TEST").as_deref() == Ok("1")
}

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../nova-e2e/tests/data/h264_32s.mp4")
}

#[test]
fn device_30s_app_engine_audio_clock() {
    if !enabled() {
        eprintln!("NOVA_AUDIO_DEVICE_TEST not set; skipping real-device app-engine test");
        return;
    }
    let player = RustPlayer::open(
        fixture(),
        Config {
            refresh_hz: 60,
            frame_capacity: 3,
            start_paused: false,
            video: false,
            audio: true,
        },
    )
    .expect("open player");
    if player.is_headless() {
        eprintln!("no device available; skipping real-device app-engine run (NOVA_MUTE?)");
        player.shutdown();
        return;
    }

    let started = Instant::now();
    let mut last_position = 0.0f64;
    let mut errors = Vec::new();
    let mut paused: Option<f64> = None;
    let mut pause_done = false;
    let mut seeked = false;
    let mut pause_delta = 0.0f64;
    let mut seek_target = 0.0f64;

    while started.elapsed() < Duration::from_secs(30) {
        let wall = started.elapsed().as_secs_f64();
        if wall >= 10.0 && paused.is_none() && !pause_done {
            player.commands().send(Command::Pause).unwrap();
            paused = Some(last_position);
        }
        if let Some(before) = paused {
            if wall >= 10.4 {
                pause_delta = (last_position - before).abs();
                player.commands().send(Command::Play).unwrap();
                paused = None;
                pause_done = true;
            }
        }
        if wall >= 20.0 && !seeked {
            player.commands().send(Command::Seek(5.0)).unwrap();
            seeked = true;
        }
        while let Ok(event) = player.events().try_recv() {
            match event {
                Event::Position(seconds, _) => last_position = seconds,
                Event::Error(error) => errors.push(error.to_string()),
                Event::State(_)
                | Event::Duration(_)
                | Event::Tracks(_)
                | Event::Chapters(_)
                | Event::Ended(_) => {}
            }
        }
        if seeked && seek_target == 0.0 && (last_position - 5.0).abs() < 0.5 {
            seek_target = last_position;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    // The seek happened at 20 s; the remaining 10 s advances media from 5 s.
    let stats = player.stats();
    println!(
        "app-engine audio: wall 30.0s last_position {:.3}s pause_delta {:.3}s \
         seek_target {:.3}s underruns {} overruns {} errors {}",
        last_position,
        pause_delta,
        seek_target,
        stats.audio_underruns,
        stats.audio_overruns,
        errors.len()
    );
    assert!(errors.is_empty(), "errors: {errors:?}");
    assert_eq!(stats.audio_underruns, 0, "device underruns");
    assert!(
        pause_delta < 0.15,
        "position moved {pause_delta:.3}s while paused"
    );
    assert!(
        seek_target > 0.0,
        "seek did not rebase to 5 s (last {last_position:.3})"
    );
    assert!(
        (14.0..=16.0).contains(&last_position),
        "media did not advance ~10 s after the seek: {last_position:.3}"
    );
    player.shutdown();
}

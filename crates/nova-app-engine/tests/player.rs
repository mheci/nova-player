//! Real-file checks for the app-facing engine. Headless: `NOVA_MUTE=1`, no
//! window, no display, no FFmpeg/mpv at runtime.
//!
//! Timing checks run in debug too, with a relaxed tolerance; release tightens
//! them to the 2% wall-versus-duration gate.

use nova_app_engine::{ChapterInfo, Command, Config, Event, RustPlayer};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, Once};
use std::time::{Duration, Instant};

/// Debug decode of 720p H.264 is CPU heavy; running these real-file tests in
/// parallel makes their timing assertions race the decoder.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|error| error.into_inner())
}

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
    chapters: Vec<ChapterInfo>,
}

fn drain_events(player: &RustPlayer, out: &mut Events) {
    while let Ok(event) = player.events().try_recv() {
        match event {
            Event::Error(error) => out.errors.push(error.to_string()),
            Event::Position(position, _) => out.positions.push(position),
            Event::Ended(_) => out.ended = true,
            Event::Duration(seconds) => out.durations.push(seconds),
            Event::Tracks(tracks) => out.tracks = tracks.len(),
            Event::Chapters(chapters) => out.chapters = chapters,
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
        ..Config::default()
    }
}

#[test]
fn wall_pacing_matches_3s_fixture_at_60_180_240_hz() {
    let _serial = serial();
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
    let _serial = serial();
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
    let _serial = serial();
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
    let _serial = serial();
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

#[test]
fn recycled_frames_return_to_the_pool() {
    let _serial = serial();
    let player = open(&fixture("h264_aac_720p_3s.mp4"), config(60));
    let mut received = 0u64;
    while received < 24 {
        let frame = player
            .frames()
            .recv_timeout(Duration::from_secs(2))
            .expect("frame");
        assert_eq!(
            frame.bgra.len(),
            frame.width as usize * frame.height as usize * 4
        );
        player.frames().recycle(frame);
        received += 1;
    }
    let stats = player.pool_stats();
    println!("pool after {received} recycled frames: {stats:?}");
    assert!(stats.recycles >= 24, "{stats:?}");
    assert!(
        stats.allocations <= 16,
        "pool allocated per frame instead of recycling: {stats:?}"
    );
}

#[test]
fn seek_after_end_clears_ended_and_returns_new_generation_frames() {
    let _serial = serial();
    let player = open(&fixture("h264_aac_720p_3s.mp4"), config(60));
    let (_, frames, events) = play_to_end(&player, Duration::from_secs(6));
    assert!(events.ended, "fixture did not reach EOF");
    assert!(frames > 0, "no frames before EOF");

    player.commands().send(Command::Seek(1.0)).unwrap();
    player.commands().send(Command::Play).unwrap();
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut fresh_pts = None;
    let mut position = None;
    let mut ended_after = false;
    while Instant::now() < deadline && fresh_pts.is_none() {
        while let Ok(event) = player.events().try_recv() {
            match event {
                Event::Position(seconds, generation) if generation > 0 => {
                    position = Some(seconds);
                }
                Event::Ended(generation) if generation > 0 => ended_after = true,
                _ => {}
            }
        }
        if let Ok(frame) = player.frames().recv_timeout(Duration::from_millis(20)) {
            if frame.generation > 0 {
                fresh_pts = Some(frame.pts);
            }
            player.frames().recycle(frame);
        }
    }
    let pts = fresh_pts.expect("no frame from the new seek generation");
    println!("post-seek pts {pts:.3}, position {position:?}");
    assert!((pts - 1.0).abs() < 0.5, "stale pre-seek frame: {pts}");
    assert!(
        position.is_some_and(|seconds| (seconds - 1.0).abs() < 0.5),
        "position did not rebase: {position:?}"
    );
    assert!(!ended_after, "pre-seek Ended event survived the seek");
}

#[test]
fn audio_disabled_is_rejected_and_video_disabled_skips_frames() {
    let _serial = serial();
    mute();
    let error = match RustPlayer::open(
        fixture("h264_aac_720p_3s.mp4"),
        Config {
            audio: false,
            ..Config::default()
        },
    ) {
        Ok(_) => panic!("audio-disabled playback must not pretend to work"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("audio"), "{error}");

    let player = open(
        &fixture("h264_aac_720p_3s.mp4"),
        Config {
            video: false,
            ..config(60)
        },
    );
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(
        player.stats().frames_sent,
        0,
        "video-disabled playback emitted frames"
    );
}

#[test]
fn chapters_are_reported_from_the_container() {
    let _serial = serial();
    mute();
    let player = open(&fixture("h264_aac_720p_3s_chapters.mp4"), config(60));
    std::thread::sleep(Duration::from_millis(100));
    let mut events = Events::default();
    drain_events(&player, &mut events);
    assert_eq!(events.chapters.len(), 2, "chapter list was not emitted");
    assert_eq!(events.chapters[0].start, 0.0);
    assert!((events.chapters[1].start - 1.5).abs() < 0.01);
    assert_eq!(events.chapters[0].title.as_deref(), Some("One"));
    assert_eq!(events.chapters[1].title.as_deref(), Some("Two"));
}

#[test]
fn audio_unavailable_falls_back_to_wall_paced_headless() {
    let _serial = serial();
    mute();
    std::env::set_var("NOVA_TEST_NO_AUDIO_DEVICE", "1");
    let player = RustPlayer::open(fixture("h264_aac_720p_3s.mp4"), config(60))
        .expect("local playback must survive a missing audio device");
    assert!(player.is_headless(), "no-device fallback was not headless");
    let frame = player
        .frames()
        .recv_timeout(Duration::from_secs(3))
        .expect("no video frames after the no-device fallback");
    assert!(!frame.bgra.is_empty());
    player.frames().recycle(frame);
    std::env::remove_var("NOVA_TEST_NO_AUDIO_DEVICE");
}

#[test]
fn probe_duration_reads_the_container_without_starting_playback() {
    let _serial = serial();
    let duration = nova_app_engine::probe_duration(fixture("h264_aac_720p_10s.mp4"))
        .expect("probe")
        .expect("duration");
    assert!((duration - 10.0).abs() < 0.5, "duration {duration}");
}

#[test]
fn extract_frame_decodes_one_local_thumbnail_without_a_subprocess() {
    let frame = nova_app_engine::extract_frame(fixture("h264_aac_720p_3s.mp4"), 1.0)
        .expect("Rust thumbnail frame");
    assert!(frame.width > 0 && frame.height > 0);
    assert_eq!(
        frame.bgra.len(),
        frame.width as usize * frame.height as usize * 4
    );
}

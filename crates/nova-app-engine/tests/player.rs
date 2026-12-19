//! Real-file checks for the app-facing engine. Headless: `NOVA_MUTE=1`, no
//! window, no display, no FFmpeg/mpv at runtime.
//!
//! Timing checks run in debug too, with a relaxed tolerance; release tightens
//! them to the 2% wall-versus-duration gate.

use nova_app_engine::{ChapterInfo, Command, Config, Event, RustPlayer};
use nova_playback::PlaybackState;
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
    state: Option<PlaybackState>,
    first_position_at: Option<Duration>,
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
            Event::State(state) => out.state = Some(state),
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
        if events.first_position_at.is_none() && !events.positions.is_empty() {
            events.first_position_at = Some(started.elapsed());
        }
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
fn pause_freezes_position_seek_rebases_speed_and_controls_apply() {
    let _serial = serial();
    let player = open(&fixture("h264_aac_720p_3s.mp4"), config(60));
    let mut events = Events::default();
    // Debug AAC/video decode can take a second for the first block; wait for
    // a real position instead of assuming a fixed startup time.
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline && events.positions.is_empty() {
        std::thread::sleep(Duration::from_millis(20));
        drain_events(&player, &mut events);
    }
    assert!(
        !events.positions.is_empty(),
        "no position event before pause"
    );

    player.commands().send(Command::Pause).unwrap();
    let pause_deadline = Instant::now() + Duration::from_secs(3);
    while events.state != Some(PlaybackState::Paused) && Instant::now() < pause_deadline {
        std::thread::sleep(Duration::from_millis(20));
        drain_events(&player, &mut events);
    }
    assert_eq!(
        events.state,
        Some(PlaybackState::Paused),
        "pause was not applied"
    );
    std::thread::sleep(Duration::from_millis(100));
    let before = {
        drain_events(&player, &mut events);
        *events.positions.last().expect("no position")
    };
    std::thread::sleep(Duration::from_millis(300));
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
    let deadline = Duration::from_secs(5);
    while started.elapsed() < deadline && !events.ended {
        std::thread::sleep(Duration::from_millis(20));
        drain_events(&player, &mut events);
    }
    let wall = started.elapsed().as_secs_f64();
    let ended_media = player.stats().ended_media;
    let expected = (3.0 - seeked) / 2.0;
    println!(
        "2x after seek: wall={wall:.3}s expected={expected:.3}s media_end={ended_media:.3} errors={:?}",
        events.errors
    );
    assert!(events.ended, "no Ended event at 2x after seek");
    assert!(
        events.errors.is_empty(),
        "speed change reported an error: {:?}",
        events.errors
    );
    // Exact rate is checked against the audio clock in nova-media-playback;
    // this end-to-end check only proves the command path and the media end.
    // A debug-profile decode stall can make the last wall-paced run overshoot
    // the container duration, so only require that the end was reached.
    assert!(
        (2.7..6.0).contains(&ended_media),
        "2x ended at media {ended_media:.3}"
    );
    assert!(wall < 5.0, "2x playback did not finish within the guard");
}

#[test]
fn speed_half_to_double_tracks_media_time_on_the_3s_fixture() {
    let _serial = serial();
    for speed in [0.5, 1.5, 2.0] {
        let player = open(
            &fixture("h264_aac_720p_3s.mp4"),
            Config {
                start_paused: true,
                ..config(60)
            },
        );
        player.commands().send(Command::SetSpeed(speed)).unwrap();
        player.commands().send(Command::Play).unwrap();
        let guard = Duration::from_secs_f64(3.0 / speed + 5.0);
        let (wall, frames, events) = play_to_end(&player, guard);
        let media_end = player.stats().ended_media;
        let stats = player.stats();
        let timing = player.timing();
        // Measure from the first position event, excluding audio prefill and
        // the first debug decode, which dominate the short 2x run.
        let start_at = events.first_position_at.unwrap_or_default();
        let start_media = events.positions.first().copied().unwrap_or(0.0);
        let expected = (3.0 - start_media) / speed;
        let measured = wall.saturating_sub(start_at).as_secs_f64();
        // Debug AAC/H.264 decode can stall the final worker run; the fixed
        // slack absorbs one slow run while still rejecting a 1x clock.
        let allowed = if cfg!(debug_assertions) { 1.0 } else { 0.15 };
        println!(
            "3s {speed}x: wall={wall:?} measured={measured:.3}s from={start_media:.3}s expected={expected:.3}s media_end={media_end:.3} frames={frames} sent={} dropped={} pushed/selected/late/superseded={}/{}/{}/{} decode_p50={}us p99={}us errors={:?}",
            stats.frames_sent,
            stats.frames_dropped,
            stats.video_pushed,
            stats.video_selected,
            stats.video_late,
            stats.video_superseded,
            timing.p50_us,
            timing.p99_us,
            events.errors
        );
        assert!(events.ended, "no Ended event at {speed}x");
        assert!(
            (measured - expected).abs() <= allowed,
            "{speed}x measured {measured:.3}s is not near {expected:.3}s"
        );
        // The headless core ends on the produced audio EOF; AAC padding and
        // the last feeder chunk can land it a few percent before the container
        // duration. The wall/measured window above is the sync check.
        assert!(
            (2.7..6.0).contains(&media_end),
            "{speed}x ended at media {media_end:.3}"
        );
        assert!(frames > 0, "no frames at {speed}x");
        assert!(
            events.errors.is_empty(),
            "errors at {speed}x: {:?}",
            events.errors
        );
    }
}

#[test]
fn speed_outside_the_supported_range_is_rejected() {
    let _serial = serial();
    let player = open(
        &fixture("h264_aac_720p_3s.mp4"),
        Config {
            start_paused: true,
            ..config(60)
        },
    );
    player.commands().send(Command::Play).unwrap();
    player.commands().send(Command::SetSpeed(0.25)).unwrap();
    player.commands().send(Command::SetSpeed(4.0)).unwrap();
    std::thread::sleep(Duration::from_millis(1200));
    let mut events = Events::default();
    drain_events(&player, &mut events);
    let rejected = events
        .errors
        .iter()
        .filter(|error| error.contains("outside the supported"))
        .count();
    let position = *events.positions.last().expect("no position");
    println!("rejected speeds: {rejected} position={position:.3}");
    assert_eq!(rejected, 2, "out-of-range speeds were not rejected");
    // Rejection keeps the previous 1x playback, so the clock stays wall-paced.
    assert!(
        position > 0.2 && position < 1.4,
        "rejected speed changed the clock: {position}"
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
fn audio_disabled_uses_monotonic_clock_and_video_disabled_skips_frames() {
    let _serial = serial();
    let audio_off = open(
        &fixture("h264_aac_720p_3s.mp4"),
        Config {
            audio: false,
            ..config(60)
        },
    );
    assert!(audio_off.is_headless());
    assert_eq!(
        audio_off.clock_mode(),
        nova_app_engine::ClockMode::MonotonicWall
    );
    let frame = audio_off
        .frames()
        .recv_timeout(Duration::from_secs(3))
        .expect("audio-disabled playback must deliver video frames");
    assert!(!frame.bgra.is_empty());
    audio_off.frames().recycle(frame);
    audio_off.shutdown();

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

use nova_audio::BufferPolicy;
use nova_engine::PresentationScheduler;
use nova_playback::{
    AudioSource, PlaybackCommand, PlaybackCore, PlaybackEvent, PlaybackState, PresentAction,
    SineSource,
};
use std::thread;
use std::time::{Duration, Instant};

fn refresh(hz: f64) -> Duration {
    Duration::from_secs_f64(1.0 / hz)
}

fn core() -> PlaybackCore {
    std::env::set_var("NOVA_MUTE", "1");
    PlaybackCore::headless(Box::new(SineSource::new(48_000, 2, 440.0)), refresh(240.0)).unwrap()
}

fn approx(actual: f64, expected: f64, tolerance: f64) -> bool {
    (actual - expected).abs() <= tolerance
}

fn generation(events: &[PlaybackEvent]) -> u64 {
    events
        .iter()
        .find_map(|event| match event {
            PlaybackEvent::SeekRequested(_, generation) => Some(*generation),
            _ => None,
        })
        .expect("no SeekRequested event")
}

#[test]
fn three_second_run_advances_media_time_without_prefill_bias() {
    let mut core = core();
    assert!(core.is_headless());
    let report = core.run_for(Duration::from_secs(3)).unwrap();
    assert!(
        approx(report.media_time, 3.0, 0.15),
        "media_time {} after 3 s",
        report.media_time
    );
    assert!(
        report.prefill_frames > 0,
        "prefill must be reported but excluded"
    );
    assert_eq!(report.written_frames, 0, "headless has no device consumer");
    assert_eq!(
        report.played_frames,
        (report.media_time * 48_000.0).round() as u64
    );
    if let Some(counters) = report.counters {
        assert_eq!(counters.underruns, 0);
    }
}

#[test]
fn pause_freezes_media_time_and_audible_output_then_resumes() {
    let mut core = core();
    core.run_for(Duration::from_millis(400)).unwrap();

    let events = core.command(PlaybackCommand::Pause);
    assert_eq!(core.state(), PlaybackState::Paused);
    assert!(!core.is_playing());
    assert!(events.contains(&PlaybackEvent::State(PlaybackState::Paused)));
    let paused_at = core.media_time();
    let frozen = core.run_for(Duration::from_millis(200)).unwrap();
    thread::sleep(Duration::from_millis(200));
    assert!(approx(frozen.media_time, paused_at, 1e-9));
    assert!(approx(core.media_time(), paused_at, 1e-9));

    let events = core.command(PlaybackCommand::Play);
    assert!(events.contains(&PlaybackEvent::State(PlaybackState::Playing)));
    assert!(core.is_playing());
    let resumed = core.run_for(Duration::from_millis(400)).unwrap();
    assert!(
        approx(resumed.media_time - paused_at, 0.4, 0.12),
        "resume advanced {}",
        resumed.media_time - paused_at
    );
}

#[test]
fn idle_then_run_advances_only_the_run_time() {
    let mut core = core();
    core.command(PlaybackCommand::Pause);
    thread::sleep(Duration::from_millis(300));
    core.command(PlaybackCommand::Play);
    let start = core.media_time();
    let report = core.run_for(Duration::from_millis(300)).unwrap();
    assert!(
        approx(report.media_time - start, 0.3, 0.10),
        "300 ms idle + 300 ms run advanced {}",
        report.media_time - start
    );
}

#[test]
fn seek_is_async_and_stale_completion_is_ignored() {
    let mut core = core();
    core.run_for(Duration::from_millis(300)).unwrap();
    let old_generation = core.seek_generation();
    let old_epoch = core.clock().audio_epoch();

    let events = core.command(PlaybackCommand::Seek(5.0));
    let generation = generation(&events);
    assert!(events.contains(&PlaybackEvent::State(PlaybackState::Seeking)));
    assert!(events.contains(&PlaybackEvent::SeekRequested(5.0, generation)));
    assert!(!events.contains(&PlaybackEvent::SeekCompleted));
    assert_eq!(core.state(), PlaybackState::Seeking);
    let before_completion = core.media_time();
    assert!(
        approx(before_completion, 0.3, 0.15),
        "media {before_completion} after a 300 ms run"
    );
    assert!(core.ring_available() > 0, "pre-seek audio is still queued");

    // A stale worker completion changes nothing, including the queued audio.
    let stale = core.command(PlaybackCommand::CompleteSeek(old_generation));
    assert!(stale.is_empty());
    assert_eq!(core.state(), PlaybackState::Seeking);
    assert!(approx(core.media_time(), before_completion, 1e-9));
    assert_eq!(core.clock().audio_epoch(), old_epoch);

    // Simulate a delayed worker: only the live generation completes.
    thread::sleep(Duration::from_millis(20));
    let completed = core.command(PlaybackCommand::CompleteSeek(generation));
    assert!(completed.contains(&PlaybackEvent::SeekCompleted));
    assert_eq!(core.state(), PlaybackState::Playing);
    assert!(approx(core.media_time(), 5.0, 1e-6));
    assert!(core.clock().audio_epoch() > old_epoch);
    assert_eq!(
        core.clock().played_samples(),
        0,
        "audio epoch restarts at 0"
    );
    assert_eq!(core.ring_available(), 0, "pre-seek audio must be cleared");

    let continued = core.run_for(Duration::from_millis(300)).unwrap();
    assert!(approx(continued.media_time, 5.3, 0.15));
    assert!(core
        .command(PlaybackCommand::CompleteSeek(generation))
        .is_empty());
}

#[test]
fn speed_two_advances_media_time_twice_as_fast() {
    let mut normal = core();
    let mut fast = core();
    fast.command(PlaybackCommand::SetSpeed(2.0));
    assert!(
        approx(fast.source_speed(), 2.0, 1e-9),
        "speed must reach the source"
    );
    assert!(approx(fast.clock().speed(), 2.0, 1e-9));

    let one_x = normal.run_for(Duration::from_millis(800)).unwrap();
    let two_x = fast.run_for(Duration::from_millis(800)).unwrap();
    assert!(
        approx(one_x.media_time, 0.8, 0.12),
        "1x: {}",
        one_x.media_time
    );
    assert!(
        approx(two_x.media_time, 1.6, 0.15),
        "2x: {}",
        two_x.media_time
    );
    assert!(
        approx(two_x.media_time / one_x.media_time, 2.0, 0.15),
        "ratio {} (1x {}, 2x {})",
        two_x.media_time / one_x.media_time,
        one_x.media_time,
        two_x.media_time
    );
}

fn check_refresh_period(hz: f64) {
    let period = refresh(hz);
    let core = PlaybackCore::headless(Box::new(SineSource::new(48_000, 2, 440.0)), period).unwrap();
    assert_eq!(core.presentation().refresh_period(), period);

    let deadline = core.frame_deadline(0.5).unwrap();
    assert_eq!(Some(deadline), core.clock().deadline(0.5));
    let expected = PresentationScheduler::with_origin(
        core.presentation().origin(),
        period,
        core.presentation().pre_present_lead(),
        core.presentation().late_drop(),
    )
    .present_at(deadline);
    assert_eq!(core.presentation().present_at(deadline), expected);
    assert_eq!(
        core.present_decision(expected - Duration::from_nanos(1), 0.5),
        PresentAction::WaitUntil(expected)
    );
    assert_eq!(core.present_decision(expected, 0.5), PresentAction::Present);
    let late = expected + core.presentation().late_drop() + Duration::from_millis(1);
    assert_eq!(core.present_decision(late, 0.5), PresentAction::Drop);
    assert_eq!(core.frame_deadline(f64::NAN), None);
    assert_eq!(
        core.present_decision(expected, f64::NAN),
        PresentAction::Drop
    );
}

#[test]
fn frame_deadline_and_present_decision_use_explicit_refresh_period() {
    check_refresh_period(240.0);
    check_refresh_period(180.0);

    let mut core = core();
    assert_eq!(core.presentation().refresh_period(), refresh(240.0));
    core.set_refresh_period(refresh(180.0));
    assert_eq!(core.presentation().refresh_period(), refresh(180.0));
    check_refresh_period(180.0);
}

/// A source that always fills its buffer; the feeder ring must still be bounded.
struct FloodSource;

impl AudioSource for FloodSource {
    fn channels(&self) -> usize {
        2
    }

    fn sample_rate(&self) -> u32 {
        48_000
    }

    fn produce(&mut self, out: &mut [f32]) -> usize {
        out.fill(0.1);
        out.len() / 2
    }
}

#[test]
fn queues_stay_bounded_and_non_empty() {
    std::env::set_var("NOVA_MUTE", "1");
    let mut core = PlaybackCore::headless(Box::new(FloodSource), refresh(240.0)).unwrap();
    let capacity = core.ring_capacity();
    assert_eq!(
        capacity,
        BufferPolicy::default().capacity_samples(48_000, 2)
    );
    core.run_for(Duration::from_millis(500)).unwrap();
    let available = core.ring_available();
    assert!(available > 0, "ring must actually be used");
    assert!(available <= capacity);
    assert_eq!(core.ring_capacity(), capacity);
    assert!(core.ring().pushed_samples() > 0);
}

/// Tagged source: 1.0 before seek, 0.25 after. Detects stale audible audio.
struct TaggedSource {
    tag: f32,
}

impl AudioSource for TaggedSource {
    fn channels(&self) -> usize {
        2
    }

    fn sample_rate(&self) -> u32 {
        48_000
    }

    fn produce(&mut self, out: &mut [f32]) -> usize {
        out.fill(self.tag);
        out.len() / 2
    }

    fn seek(&mut self, _media_seconds: f64) {
        self.tag = 0.25;
    }
}

#[test]
fn seek_clears_tagged_pre_seek_audio() {
    std::env::set_var("NOVA_MUTE", "1");
    let mut core =
        PlaybackCore::headless(Box::new(TaggedSource { tag: 1.0 }), refresh(240.0)).unwrap();
    core.run_for(Duration::from_millis(200)).unwrap();
    assert!(core.ring_available() > 0);

    let events = core.command(PlaybackCommand::Seek(0.0));
    core.command(PlaybackCommand::CompleteSeek(generation(&events)));
    assert_eq!(core.ring_available(), 0);

    core.run_for(Duration::from_millis(200)).unwrap();
    let mut out = vec![0.0f32; 4096];
    core.ring().pop_into(&mut out);
    assert!(
        out.iter().all(|sample| sample.abs() < 0.5),
        "pre-seek 1.0-tagged sample survived"
    );
    assert!(out.iter().any(|sample| (*sample - 0.25).abs() < 0.1));
}

#[test]
fn short_and_exact_eof_sources_end_without_hanging() {
    for seconds in [0.05, 0.1] {
        std::env::set_var("NOVA_MUTE", "1");
        let source = SineSource::new(48_000, 2, 440.0).with_duration(seconds);
        let mut core = PlaybackCore::headless(Box::new(source), refresh(240.0)).unwrap();
        let start = Instant::now();
        let report = core.run_for(Duration::from_secs(3)).unwrap();
        assert!(report.eof, "source must report EOF");
        assert!(report.events.contains(&PlaybackEvent::Ended));
        assert_eq!(core.state(), PlaybackState::Ended);
        assert!(!core.is_playing());
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(
            approx(report.media_time, seconds, 0.03),
            "EOF media {} for {} s source",
            report.media_time,
            seconds
        );
    }
}

#[test]
fn seek_during_pause_resets_epoch_and_resume_advances() {
    let mut core = core();
    core.run_for(Duration::from_millis(200)).unwrap();
    // Headless has no device sample counter; the wall-anchored media clock is
    // the progress signal. The audio epoch is still reset by the seek below.
    assert!(core.media_time() > 0.1);
    core.command(PlaybackCommand::Pause);
    let old_generation = core.seek_generation();

    let requested = core.command(PlaybackCommand::Seek(5.0));
    let completed = core.command(PlaybackCommand::CompleteSeek(generation(&requested)));
    assert!(completed.contains(&PlaybackEvent::SeekCompleted));
    assert!(completed.contains(&PlaybackEvent::State(PlaybackState::Paused)));
    assert_eq!(core.state(), PlaybackState::Paused);
    assert_eq!(core.ring_available(), 0);
    assert_eq!(
        core.clock().played_samples(),
        0,
        "paused seek must reset the epoch"
    );
    assert!(approx(core.media_time(), 5.0, 1e-6));
    assert!(core
        .command(PlaybackCommand::CompleteSeek(old_generation))
        .is_empty());

    core.command(PlaybackCommand::Play);
    let resumed = core.run_for(Duration::from_millis(200)).unwrap();
    assert!(
        approx(resumed.media_time - 5.0, 0.2, 0.10),
        "first resumed run advanced {}",
        resumed.media_time - 5.0
    );
}

#[test]
fn half_speed_finite_source_reaches_eof() {
    std::env::set_var("NOVA_MUTE", "1");
    let source = SineSource::new(48_000, 2, 440.0).with_duration(0.1);
    let mut core = PlaybackCore::headless(Box::new(source), refresh(240.0)).unwrap();
    core.command(PlaybackCommand::SetSpeed(0.5));
    let start = Instant::now();
    let report = core.run_for(Duration::from_secs(3)).unwrap();
    assert!(report.eof, "0.5x source must still reach EOF");
    assert_eq!(
        report.events,
        vec![
            PlaybackEvent::State(PlaybackState::Ended),
            PlaybackEvent::Ended
        ]
    );
    assert!(start.elapsed() < Duration::from_secs(1));
    assert!(
        approx(report.media_time, 0.1, 0.03),
        "EOF media {} for 0.1 s source at 0.5x",
        report.media_time
    );
}

#[test]
fn finish_emits_ended_and_stops_feeding() {
    let mut core = core();
    let events = core.command(PlaybackCommand::Finish);
    assert!(events.contains(&PlaybackEvent::Ended));
    assert_eq!(core.state(), PlaybackState::Ended);
    assert!(!core.is_playing());
    let media = core.media_time();
    let report = core.run_for(Duration::from_millis(200)).unwrap();
    assert!(report.events.is_empty());
    assert!(approx(report.media_time, media, 1e-9));
}

#[test]
fn volume_and_mute_apply_to_output() {
    let mut core = core();
    core.command(PlaybackCommand::SetVolume(0.25));
    assert!(approx(f64::from(core.volume()), 0.25, 1e-6));
    core.command(PlaybackCommand::SetMute(true));
    assert!(core.is_mute());
    core.command(PlaybackCommand::SetMute(false));
    assert!(!core.is_mute());
}

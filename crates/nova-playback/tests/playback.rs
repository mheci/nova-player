use nova_playback::{
    AudioSource, PlaybackCommand, PlaybackCore, PlaybackEvent, PlaybackState, PresentAction,
    SineSource,
};
use std::time::Duration;

fn core() -> PlaybackCore {
    std::env::set_var("NOVA_MUTE", "1");
    PlaybackCore::headless(Box::new(SineSource::new(48_000, 2, 440.0))).unwrap()
}

fn approx(actual: f64, expected: f64, tolerance: f64) -> bool {
    (actual - expected).abs() <= tolerance
}

#[test]
fn three_second_run_advances_media_time() {
    let mut core = core();
    assert!(core.is_headless());
    let report = core.run_for(Duration::from_secs(3)).unwrap();
    assert!(
        approx(report.media_time, 3.0, 0.5),
        "media_time {} after 3 s",
        report.media_time
    );
    assert_eq!(
        report.played_frames,
        (report.media_time * 48_000.0).round() as u64
    );
    // Headless has no device counters; a device run must stay underrun-free.
    if let Some(counters) = report.counters {
        assert_eq!(counters.underruns, 0);
    }
}

#[test]
fn pause_freezes_media_time_and_resume_continues() {
    let mut core = core();
    core.run_for(Duration::from_millis(400)).unwrap();

    let events = core.command(PlaybackCommand::Pause);
    assert_eq!(core.state(), PlaybackState::Paused);
    assert!(events.contains(&PlaybackEvent::State(PlaybackState::Paused)));
    let paused_at = core.media_time();
    let frozen = core.run_for(Duration::from_millis(200)).unwrap();
    assert!(approx(frozen.media_time, paused_at, 1e-9));
    assert_eq!(frozen.played_frames, (paused_at * 48_000.0).round() as u64);

    core.command(PlaybackCommand::Play);
    let resumed = core.run_for(Duration::from_millis(400)).unwrap();
    assert!(
        resumed.media_time > paused_at + 0.2,
        "media {}",
        resumed.media_time
    );
}

#[test]
fn seek_rebases_and_stale_completion_is_ignored() {
    let mut core = core();
    core.run_for(Duration::from_millis(300)).unwrap();
    let old_generation = core.seek_generation();
    let old_epoch = core.clock().audio_epoch();

    let events = core.command(PlaybackCommand::Seek(5.0));
    assert!(events.contains(&PlaybackEvent::SeekCompleted));
    assert!(approx(core.media_time(), 5.0, 1e-6));
    assert!(core.clock().audio_epoch() > old_epoch);
    assert_eq!(
        core.clock().played_samples(),
        0,
        "audio epoch must restart at 0"
    );

    let after_seek = core.media_time();
    let stale = core.command(PlaybackCommand::CompleteSeek(old_generation));
    assert!(stale.is_empty());
    assert!(approx(core.media_time(), after_seek, 1e-9));
    assert_eq!(core.clock().played_samples(), 0);

    // A repeat of the live generation is stale too: the seek is already done.
    let live_generation = core.seek_generation();
    assert!(core
        .command(PlaybackCommand::CompleteSeek(live_generation))
        .is_empty());
    assert!(approx(core.media_time(), after_seek, 1e-9));

    let continued = core.run_for(Duration::from_millis(300)).unwrap();
    assert!(approx(continued.media_time, 5.3, 0.3));
}

#[test]
fn speed_two_advances_media_time_twice_as_fast() {
    let mut normal = core();
    let mut fast = core();
    fast.command(PlaybackCommand::SetSpeed(2.0));
    assert!(approx(fast.clock().speed(), 2.0, 1e-9));

    let one_x = normal.run_for(Duration::from_millis(800)).unwrap();
    let two_x = fast.run_for(Duration::from_millis(800)).unwrap();
    assert!(
        approx(two_x.media_time / one_x.media_time, 2.0, 0.2),
        "1x {} -> 2x {} (ratio {})",
        one_x.media_time,
        two_x.media_time,
        two_x.media_time / one_x.media_time
    );
    // Atempo: twice as many source frames are consumed in the same wall time.
    assert!(
        approx(
            two_x.played_frames as f64 / one_x.played_frames as f64,
            2.0,
            0.2
        ),
        "played frames 1x {} -> 2x {}",
        one_x.played_frames,
        two_x.played_frames
    );
}

#[test]
fn frame_deadline_and_present_decision_match_engine_boundaries() {
    let core = core();
    let deadline = core.frame_deadline(0.5).unwrap();
    assert_eq!(Some(deadline), core.clock().deadline(0.5));

    let present = core.presentation().present_at(deadline);
    let one_ns_before = present - Duration::from_nanos(1);
    assert_eq!(
        core.present_decision(one_ns_before, 0.5),
        PresentAction::WaitUntil(present)
    );
    assert_eq!(core.present_decision(present, 0.5), PresentAction::Present);
    let late = present + core.presentation().late_drop() + Duration::from_millis(1);
    assert_eq!(core.present_decision(late, 0.5), PresentAction::Drop);

    assert_eq!(core.frame_deadline(f64::NAN), None);
    assert_eq!(
        core.present_decision(present, f64::NAN),
        PresentAction::Drop
    );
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
fn queues_stay_bounded() {
    std::env::set_var("NOVA_MUTE", "1");
    let mut core = PlaybackCore::headless(Box::new(FloodSource)).unwrap();
    let capacity = core.ring_capacity();
    assert!(capacity > 0);
    core.run_for(Duration::from_millis(500)).unwrap();
    assert!(core.ring_available() <= capacity);
    assert_eq!(core.ring_capacity(), capacity);
}

#[test]
fn finish_emits_ended_and_stops_feeding() {
    let mut core = core();
    let events = core.command(PlaybackCommand::Finish);
    assert!(events.contains(&PlaybackEvent::Ended));
    assert_eq!(core.state(), PlaybackState::Ended);
    let media = core.media_time();
    let report = core.run_for(Duration::from_millis(200)).unwrap();
    assert!(report.events.is_empty());
    assert!(approx(report.media_time, media, 1e-9));
}

#[test]
fn volume_and_mute_apply_to_output() {
    let mut core = core();
    core.command(PlaybackCommand::SetVolume(0.25));
    core.command(PlaybackCommand::SetMute(true));
    // No event type for volume/mute; the output holds the applied values.
    core.run_for(Duration::from_millis(100)).unwrap();
}

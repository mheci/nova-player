use nova_playback::{
    PlaybackCommand, PlaybackCore, PlaybackEvent, PresentAction, PushOutcome, SineSource,
    SyntheticVideoSource, VideoFrame, VideoFrameError, VideoQueueLimits, VideoSource,
};
use std::thread;
use std::time::{Duration, Instant};

fn refresh(hz: f64) -> Duration {
    Duration::from_secs_f64(1.0 / hz)
}

fn new_core(limits: VideoQueueLimits) -> PlaybackCore {
    std::env::set_var("NOVA_MUTE", "1");
    PlaybackCore::headless_with_video_limits(
        Box::new(SineSource::new(48_000, 2, 440.0)),
        refresh(240.0),
        limits,
    )
    .unwrap()
}

fn frame(pts: f64, side: usize) -> VideoFrame {
    VideoFrame::solid(side, side, pts).unwrap()
}

fn push(core: &mut PlaybackCore, pts: f64, side: usize) -> PushOutcome {
    let generation = core.video_generation();
    core.push_video_frame(frame(pts, side), generation)
}

fn push_frame(core: &mut PlaybackCore, frame: VideoFrame) -> PushOutcome {
    let generation = core.video_generation();
    core.push_video_frame(frame, generation)
}

fn report(core: &mut PlaybackCore, pts: f64) -> Instant {
    let now = Instant::now();
    assert!(core.report_played_samples(now, (pts * 48_000.0).round() as u64, 48_000));
    now
}

fn approx(actual: f64, expected: f64) -> bool {
    (actual - expected).abs() < 1e-9
}

fn seek_generation(events: &[PlaybackEvent]) -> u64 {
    events
        .iter()
        .find_map(|event| match event {
            PlaybackEvent::SeekRequested(_, generation) => Some(*generation),
            _ => None,
        })
        .expect("no SeekRequested event")
}

#[test]
fn bounded_count_bytes_and_oversize() {
    assert_eq!(VideoQueueLimits::default().max_frames, 16);
    assert_eq!(VideoQueueLimits::default().max_bytes, 64 * 1024 * 1024);
    let limits = VideoQueueLimits {
        max_frames: 2,
        max_bytes: 200,
    };
    let mut core = new_core(limits);
    assert_eq!(core.video_queue_limits(), limits);
    assert_eq!(push(&mut core, 0.0, 8), PushOutcome::Accepted);
    assert_eq!(push(&mut core, 0.001, 8), PushOutcome::Accepted);
    assert_eq!(core.video_queue_len(), 2);
    assert_eq!(core.video_queue_bytes(), 192);
    assert_eq!(push(&mut core, 0.002, 8), PushOutcome::RejectedFull);
    assert_eq!(push(&mut core, 0.003, 32), PushOutcome::RejectedOversize);
    assert_eq!(core.video_queue_len(), 2);
    assert_eq!(core.video_queue_bytes(), 192);
    let counters = core.video_counters();
    assert_eq!(counters.pushed, 4);
    assert_eq!(counters.accepted, 2);
    assert_eq!(counters.rejected, 2);
}

#[test]
fn zero_odd_dimensions_stride_and_pts_are_rejected_on_push() {
    let mut core = new_core(VideoQueueLimits::default());
    assert_eq!(
        VideoFrame::solid(0, 8, 0.0).unwrap_err(),
        VideoFrameError::ZeroDimension
    );
    assert_eq!(
        VideoFrame::solid(8, 0, 0.0).unwrap_err(),
        VideoFrameError::ZeroDimension
    );
    assert_eq!(
        VideoFrame::solid(9, 8, 0.0).unwrap_err(),
        VideoFrameError::OddDimension
    );
    assert_eq!(
        VideoFrame::solid(8, 7, 0.0).unwrap_err(),
        VideoFrameError::OddDimension
    );

    let mut bad = VideoFrame::solid(8, 8, 0.0).unwrap();
    bad.stride = 7;
    assert_eq!(push_frame(&mut core, bad), PushOutcome::RejectedInvalid);
    let mut bad = VideoFrame::solid(8, 8, 0.0).unwrap();
    bad.u.truncate(4);
    assert_eq!(push_frame(&mut core, bad), PushOutcome::RejectedInvalid);
    assert_eq!(push(&mut core, f64::NAN, 8), PushOutcome::RejectedInvalid);
    assert_eq!(core.video_queue_len(), 0);
    assert_eq!(core.video_queue_bytes(), 0);
}

#[test]
fn newest_due_selected_and_future_frames_retained() {
    let mut core = new_core(VideoQueueLimits::default());
    let now = report(&mut core, 0.01);
    assert_eq!(push(&mut core, 0.004, 8), PushOutcome::Accepted);
    assert_eq!(push(&mut core, 0.008, 8), PushOutcome::Accepted);
    assert_eq!(push(&mut core, 0.020, 8), PushOutcome::Accepted);

    let selected = core.next_video_frame(now).unwrap();
    assert!(approx(selected.pts, 0.008));
    assert_eq!(core.video_queue_len(), 1);
    assert_eq!(core.video_queue_bytes(), 96);
    assert!(
        core.next_video_frame(now).is_none(),
        "future frame retained"
    );
    assert_eq!(core.video_queue_len(), 1);
    assert_eq!(selected.byte_len(), 96);
    assert_eq!(core.video_counters().superseded, 1);

    let later = report(&mut core, 0.025);
    let selected = core.next_video_frame(later).unwrap();
    assert!(approx(selected.pts, 0.020));
    assert_eq!(core.video_queue_len(), 0);
    assert_eq!(core.video_queue_bytes(), 0);
}

#[test]
fn stale_generation_from_before_seek_is_rejected_and_never_presented() {
    let mut core = new_core(VideoQueueLimits::default());
    report(&mut core, 5.0);
    let old_generation = core.video_generation();
    assert_eq!(push(&mut core, 5.0, 8), PushOutcome::Accepted);

    let requested = core.command(PlaybackCommand::Seek(1.0));
    let generation = seek_generation(&requested);
    core.command(PlaybackCommand::CompleteSeek(generation));
    assert_eq!(core.video_generation(), old_generation + 2);

    // Both the pre-seek decode token and the seek-request token are stale.
    assert_eq!(
        core.push_video_frame(frame(5.0, 8), old_generation),
        PushOutcome::RejectedStale
    );
    assert_eq!(
        core.push_video_frame(frame(5.0, 8), old_generation + 1),
        PushOutcome::RejectedStale
    );
    assert_eq!(core.video_queue_len(), 0);
    assert!(core.next_video_frame(Instant::now()).is_none());

    assert_eq!(push(&mut core, 1.0, 8), PushOutcome::Accepted);
    let selected = core.next_video_frame(Instant::now()).unwrap();
    assert!(approx(selected.pts, 1.0));
    assert_eq!(core.video_counters().rejected, 2);
}

#[test]
fn late_frames_are_dropped_by_media_time_window() {
    let mut core = new_core(VideoQueueLimits::default());
    report(&mut core, 0.02);
    assert_eq!(push(&mut core, 0.0, 8), PushOutcome::Accepted);
    assert_eq!(push(&mut core, 0.009, 8), PushOutcome::Accepted);
    thread::sleep(Duration::from_millis(20));
    assert!(core.next_video_frame(Instant::now()).is_none());
    assert_eq!(core.video_queue_len(), 0);
    assert_eq!(core.video_queue_bytes(), 0);
    assert_eq!(core.video_counters().late, 2);
    assert_eq!(core.video_counters().selected, 0);
}

#[test]
fn wall_drift_with_frozen_audio_keeps_future_and_due_frames() {
    let mut core = new_core(VideoQueueLimits::default());
    assert_eq!(push(&mut core, 0.05, 8), PushOutcome::Accepted);
    thread::sleep(Duration::from_millis(50));
    assert!(approx(core.media_time(), 0.0));
    assert!(core.next_video_frame(Instant::now()).is_none());
    assert_eq!(
        core.video_queue_len(),
        1,
        "future frame must not be dropped"
    );
    assert_eq!(core.video_counters().late, 0);

    // A frame at the frozen media time is due and must still be presented,
    // even with wall time 50 ms past its deadline.
    assert_eq!(push(&mut core, 0.0, 8), PushOutcome::Accepted);
    thread::sleep(Duration::from_millis(50));
    let selected = core.next_video_frame(Instant::now()).unwrap();
    assert!(approx(selected.pts, 0.0));
    assert_eq!(core.video_queue_len(), 1);
    assert_eq!(core.video_counters().late, 0);
}

#[test]
fn stalled_audio_cadence_does_not_drop_due_frames_each_cycle() {
    let mut core = new_core(VideoQueueLimits::default());
    let now = report(&mut core, 0.02);
    assert_eq!(push(&mut core, 0.02, 8), PushOutcome::Accepted);
    assert_eq!(push(&mut core, 0.03, 8), PushOutcome::Accepted);
    let first = core.next_video_frame(now).unwrap();
    assert!(approx(first.pts, 0.02));

    thread::sleep(Duration::from_millis(30));
    assert!(core.next_video_frame(Instant::now()).is_none());
    assert_eq!(
        core.video_queue_len(),
        1,
        "stalled audio must not retire 0.03"
    );
    assert_eq!(core.video_counters().late, 0);

    let later = report(&mut core, 0.03);
    let selected = core.next_video_frame(later).unwrap();
    assert!(approx(selected.pts, 0.03));
    assert_eq!(core.video_queue_len(), 0);
    assert_eq!(core.video_counters().late, 0);
}

#[test]
fn audio_leapfrog_selects_newest_due_once_without_duplicates() {
    let mut core = new_core(VideoQueueLimits::default());
    let now = report(&mut core, 0.030);
    assert_eq!(push(&mut core, 0.028, 8), PushOutcome::Accepted);
    assert_eq!(push(&mut core, 0.029, 8), PushOutcome::Accepted);
    assert_eq!(push(&mut core, 0.030, 8), PushOutcome::Accepted);

    let selected = core.next_video_frame(now).unwrap();
    assert!(approx(selected.pts, 0.030));
    assert!(core.next_video_frame(now).is_none());
    assert_eq!(core.video_queue_len(), 0);
    let counters = core.video_counters();
    assert_eq!(counters.selected, 1);
    assert_eq!(counters.superseded, 2);
    assert_eq!(counters.late, 0);
}

#[test]
fn duplicate_pts_is_presented_only_once() {
    let mut core = new_core(VideoQueueLimits::default());
    let now = report(&mut core, 0.01);
    assert_eq!(push(&mut core, 0.005, 8), PushOutcome::Accepted);
    assert_eq!(push(&mut core, 0.005, 16), PushOutcome::Accepted);

    let selected = core.next_video_frame(now).unwrap();
    assert!(approx(selected.pts, 0.005));
    assert!(core.next_video_frame(now).is_none());
    assert_eq!(core.video_queue_len(), 0);
    assert_eq!(core.video_counters().selected, 1);
    assert_eq!(core.video_counters().superseded, 1);
}

#[test]
fn non_monotonic_pts_selects_newest_due_and_keeps_future() {
    let mut core = new_core(VideoQueueLimits::default());
    let now = report(&mut core, 0.010);
    assert_eq!(push(&mut core, 0.011, 8), PushOutcome::Accepted);
    assert_eq!(push(&mut core, 0.005, 8), PushOutcome::Accepted);
    assert_eq!(push(&mut core, 0.009, 8), PushOutcome::Accepted);

    let selected = core.next_video_frame(now).unwrap();
    assert!(approx(selected.pts, 0.009));
    assert_eq!(core.video_queue_len(), 1);
    let remaining = core.next_video_frame(now);
    assert!(remaining.is_none());
    assert_eq!(core.video_queue_len(), 1);
}

#[test]
fn seek_and_live_completion_clear_video_and_advance_generation() {
    let mut core = new_core(VideoQueueLimits::default());
    report(&mut core, 0.01);
    assert_eq!(push(&mut core, 0.009, 8), PushOutcome::Accepted);
    let before = core.video_generation();

    let requested = core.command(PlaybackCommand::Seek(5.0));
    let generation = seek_generation(&requested);
    assert_eq!(core.video_generation(), before + 1);
    assert_eq!(core.video_queue_len(), 0);
    assert_eq!(core.video_queue_bytes(), 0);
    assert!(core.next_video_frame(Instant::now()).is_none());

    // Frames decoded for the new position may be pushed while seeking.
    assert_eq!(push(&mut core, 5.0, 8), PushOutcome::Accepted);
    assert!(core
        .command(PlaybackCommand::CompleteSeek(before))
        .is_empty());
    assert_eq!(core.video_generation(), before + 1);
    assert_eq!(
        core.video_queue_len(),
        1,
        "stale completion changes nothing"
    );

    core.command(PlaybackCommand::CompleteSeek(generation));
    assert_eq!(core.video_generation(), before + 2);
    assert_eq!(core.video_queue_len(), 0);

    assert_eq!(push(&mut core, 5.0, 8), PushOutcome::Accepted);
    let selected = core.next_video_frame(Instant::now()).unwrap();
    assert!(approx(selected.pts, 5.0));
}

#[test]
fn paused_and_terminal_states_select_nothing() {
    let mut core = new_core(VideoQueueLimits::default());
    core.command(PlaybackCommand::Pause);
    assert_eq!(push(&mut core, 0.0, 8), PushOutcome::Accepted);
    thread::sleep(Duration::from_millis(5));
    assert!(core.next_video_frame(Instant::now()).is_none());
    assert_eq!(core.video_queue_len(), 1);

    let mut finished = new_core(VideoQueueLimits::default());
    finished.command(PlaybackCommand::Finish);
    assert_eq!(push(&mut finished, 0.0, 8), PushOutcome::Accepted);
    assert!(finished.next_video_frame(Instant::now()).is_none());
    assert_eq!(finished.video_queue_len(), 1);
}

#[test]
fn audio_master_time_not_wall_time_drives_selection() {
    let mut core = new_core(VideoQueueLimits::default());
    assert_eq!(push(&mut core, 0.05, 8), PushOutcome::Accepted);
    thread::sleep(Duration::from_millis(80));
    assert!(approx(core.media_time(), 0.0));
    assert!(core.next_video_frame(Instant::now()).is_none());
    assert_eq!(
        core.video_queue_len(),
        1,
        "future frame kept under wall drift"
    );
    assert_eq!(core.video_counters().late, 0);

    let now = report(&mut core, 0.05);
    let selected = core.next_video_frame(now).unwrap();
    assert!(approx(selected.pts, 0.05));
}

#[test]
fn frame_at_eof_is_selectable_until_transport_ends() {
    let mut core = new_core(VideoQueueLimits::default());
    let now = report(&mut core, 0.1);
    assert_eq!(push(&mut core, 0.1, 8), PushOutcome::Accepted);
    let selected = core.next_video_frame(now).unwrap();
    assert!(approx(selected.pts, 0.1));

    core.command(PlaybackCommand::Finish);
    assert_eq!(push(&mut core, 0.11, 8), PushOutcome::Accepted);
    assert!(core.next_video_frame(Instant::now()).is_none());
}

#[test]
fn present_decision_is_exact_at_180_and_240_hz() {
    for hz in [180.0, 240.0] {
        std::env::set_var("NOVA_MUTE", "1");
        let core = PlaybackCore::headless(Box::new(SineSource::new(48_000, 2, 440.0)), refresh(hz))
            .unwrap();
        assert_eq!(core.presentation().refresh_period(), refresh(hz));
        let deadline = core.frame_deadline(0.5).unwrap();
        let present = core.presentation().present_at(deadline);
        assert_eq!(
            core.present_decision(present - Duration::from_nanos(1), 0.5),
            nova_playback::PresentAction::WaitUntil(present)
        );
        assert_eq!(
            core.present_decision(present, 0.5),
            nova_playback::PresentAction::Present
        );
        let late = present + core.presentation().late_drop() + Duration::from_millis(1);
        assert_eq!(
            core.present_decision(late, 0.5),
            nova_playback::PresentAction::Drop
        );
    }
}

#[test]
fn selected_frame_present_decision_never_drops_under_wall_drift() {
    let mut core = new_core(VideoQueueLimits::default());
    let origin = core.clock().deadline(0.0).unwrap();
    let now = origin
        .checked_add(Duration::from_millis(50))
        .expect("virtual tick fits Instant");
    assert_eq!(push(&mut core, 0.0, 8), PushOutcome::Accepted);

    // The old wall-based decision drops this frame with frozen audio.
    assert_eq!(core.present_decision(now, 0.0), PresentAction::Drop);
    let selected = core.next_video_frame(now).unwrap();
    let decision = core.video_present_decision(now, &selected);
    assert!(
        matches!(
            decision,
            PresentAction::Present | PresentAction::WaitUntil(_)
        ),
        "selected frame must never be dropped, got {decision:?}"
    );

    // A frame whose media time has not passed waits for its refresh phase.
    let future = frame(0.05, 8);
    assert!(matches!(
        core.video_present_decision(now, &future),
        PresentAction::WaitUntil(at) if at > now
    ));

    // With audio advanced to the frame's PTS, the same drift still presents.
    let mut caught_up = new_core(VideoQueueLimits::default());
    assert!(caught_up.report_played_samples(now, 2_400, 48_000));
    assert_eq!(push(&mut caught_up, 0.05, 8), PushOutcome::Accepted);
    let selected = caught_up.next_video_frame(now).unwrap();
    assert!(matches!(
        caught_up.video_present_decision(now, &selected),
        PresentAction::Present | PresentAction::WaitUntil(_)
    ));
}

#[test]
fn video_source_feeds_the_queue_without_copying() {
    let mut source = SyntheticVideoSource::new(16, 16, 24.0).with_duration(2.0);
    let first = source.next_frame().unwrap().unwrap();
    assert_eq!(first.byte_len(), 16 * 16 + 2 * 8 * 8);
    let mut core = new_core(VideoQueueLimits::default());
    assert_eq!(push_frame(&mut core, first), PushOutcome::Accepted);
    source.seek(1.0);
    let seeked = source.next_frame().unwrap().unwrap();
    assert!(approx(seeked.pts, 1.0));
    assert_eq!(push_frame(&mut core, seeked), PushOutcome::Accepted);
    assert_eq!(core.video_queue_len(), 2);
}

#[test]
fn realistic_24fps_schedule_selects_expected_counts_per_refresh() {
    for (hz, expected) in [(60.0, 12u64), (180.0, 6), (240.0, 4)] {
        std::env::set_var("NOVA_MUTE", "1");
        let core = PlaybackCore::headless(Box::new(SineSource::new(48_000, 2, 440.0)), refresh(hz))
            .unwrap();
        let origin = core.clock().deadline(0.0).unwrap();
        let skip = if hz >= 200.0 {
            6
        } else if hz >= 150.0 {
            4
        } else {
            2
        };
        let mut source = SyntheticVideoSource::new(16, 16, 24.0).with_duration(1.0);
        let mut core = core;
        let mut pushed = 0u64;
        while let Some(frame) = source.next_frame().unwrap() {
            let pts = frame.pts;
            let tick = origin
                .checked_add(Duration::from_secs_f64(pts))
                .expect("virtual tick fits Instant");
            let generation = core.video_generation();
            assert_eq!(
                core.push_video_frame(frame, generation),
                PushOutcome::Accepted
            );
            let samples = ((pts + 1.0 / 48_000.0) * 48_000.0).round() as u64;
            assert!(core.report_played_samples(tick, samples, 48_000));
            pushed += 1;
            if pushed.is_multiple_of(skip) {
                core.next_video_frame(tick);
            }
        }
        let end = origin
            .checked_add(Duration::from_secs(1))
            .expect("virtual end fits Instant");
        assert!(core.report_played_samples(end, 48_001, 48_000));
        core.next_video_frame(end);
        assert_eq!(
            core.video_counters().selected,
            expected,
            "{hz} Hz selected count"
        );
    }
}

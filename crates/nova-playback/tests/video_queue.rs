use nova_playback::{
    PlaybackCommand, PlaybackCore, PlaybackEvent, PushOutcome, SineSource, SyntheticVideoSource,
    VideoFrame, VideoFrameError, VideoQueueLimits, VideoSource,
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

fn report(core: &mut PlaybackCore, pts: f64) -> Instant {
    let now = Instant::now();
    assert!(core.report_played_samples(now, (pts * 48_000.0).round() as u64, 48_000,));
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
    assert_eq!(core.push_video_frame(frame(0.0, 8)), PushOutcome::Accepted);
    assert_eq!(
        core.push_video_frame(frame(0.001, 8)),
        PushOutcome::Accepted
    );
    assert_eq!(core.video_queue_len(), 2);
    assert_eq!(core.video_queue_bytes(), 192);
    assert_eq!(
        core.push_video_frame(frame(0.002, 8)),
        PushOutcome::RejectedFull
    );
    assert_eq!(
        core.push_video_frame(frame(0.003, 32)),
        PushOutcome::RejectedOversize
    );
    assert_eq!(core.video_queue_len(), 2);
    assert_eq!(core.video_queue_bytes(), 192);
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
    assert_eq!(core.push_video_frame(bad), PushOutcome::RejectedInvalid);
    let mut bad = VideoFrame::solid(8, 8, 0.0).unwrap();
    bad.u.truncate(4);
    assert_eq!(core.push_video_frame(bad), PushOutcome::RejectedInvalid);
    assert_eq!(
        core.push_video_frame(frame(f64::NAN, 8)),
        PushOutcome::RejectedInvalid
    );
    assert_eq!(core.video_queue_len(), 0);
    assert_eq!(core.video_queue_bytes(), 0);
}

#[test]
fn newest_due_selected_and_future_frames_retained() {
    let mut core = new_core(VideoQueueLimits::default());
    let now = report(&mut core, 0.01);
    assert_eq!(
        core.push_video_frame(frame(0.004, 8)),
        PushOutcome::Accepted
    );
    assert_eq!(
        core.push_video_frame(frame(0.008, 8)),
        PushOutcome::Accepted
    );
    assert_eq!(
        core.push_video_frame(frame(0.020, 8)),
        PushOutcome::Accepted
    );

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

    let later = report(&mut core, 0.025);
    let selected = core.next_video_frame(later).unwrap();
    assert!(approx(selected.pts, 0.020));
    assert_eq!(core.video_queue_len(), 0);
    assert_eq!(core.video_queue_bytes(), 0);
}

#[test]
fn late_frames_are_dropped_by_presentation_scheduler() {
    let mut core = new_core(VideoQueueLimits::default());
    report(&mut core, 0.01);
    assert_eq!(core.push_video_frame(frame(0.0, 8)), PushOutcome::Accepted);
    assert_eq!(
        core.push_video_frame(frame(0.009, 8)),
        PushOutcome::Accepted
    );
    thread::sleep(Duration::from_millis(20));
    assert!(core.next_video_frame(Instant::now()).is_none());
    assert_eq!(core.video_queue_len(), 0);
    assert_eq!(core.video_queue_bytes(), 0);
}

#[test]
fn non_monotonic_pts_selects_newest_due_and_keeps_future() {
    let mut core = new_core(VideoQueueLimits::default());
    let now = report(&mut core, 0.010);
    assert_eq!(
        core.push_video_frame(frame(0.011, 8)),
        PushOutcome::Accepted
    );
    assert_eq!(
        core.push_video_frame(frame(0.005, 8)),
        PushOutcome::Accepted
    );
    assert_eq!(
        core.push_video_frame(frame(0.009, 8)),
        PushOutcome::Accepted
    );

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
    assert_eq!(
        core.push_video_frame(frame(0.009, 8)),
        PushOutcome::Accepted
    );
    let before = core.video_generation();

    let requested = core.command(PlaybackCommand::Seek(5.0));
    let generation = seek_generation(&requested);
    assert_eq!(core.video_generation(), before + 1);
    assert_eq!(core.video_queue_len(), 0);
    assert_eq!(core.video_queue_bytes(), 0);
    assert!(core.next_video_frame(Instant::now()).is_none());

    // Frames decoded for the new position may be pushed while seeking.
    assert_eq!(core.push_video_frame(frame(5.0, 8)), PushOutcome::Accepted);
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

    assert_eq!(core.push_video_frame(frame(5.0, 8)), PushOutcome::Accepted);
    let selected = core.next_video_frame(Instant::now()).unwrap();
    assert!(approx(selected.pts, 5.0));
}

#[test]
fn paused_and_terminal_states_select_nothing() {
    let mut core = new_core(VideoQueueLimits::default());
    core.command(PlaybackCommand::Pause);
    assert_eq!(core.push_video_frame(frame(0.0, 8)), PushOutcome::Accepted);
    thread::sleep(Duration::from_millis(5));
    assert!(core.next_video_frame(Instant::now()).is_none());
    assert_eq!(core.video_queue_len(), 1);

    let mut finished = new_core(VideoQueueLimits::default());
    finished.command(PlaybackCommand::Finish);
    assert_eq!(
        finished.push_video_frame(frame(0.0, 8)),
        PushOutcome::Accepted
    );
    assert!(finished.next_video_frame(Instant::now()).is_none());
    assert_eq!(finished.video_queue_len(), 1);
}

#[test]
fn audio_master_time_not_wall_time_drives_selection() {
    let mut core = new_core(VideoQueueLimits::default());
    assert_eq!(core.push_video_frame(frame(0.05, 8)), PushOutcome::Accepted);
    thread::sleep(Duration::from_millis(80));
    // Media time never left zero: wall time alone makes the frame late, not due.
    assert!(approx(core.media_time(), 0.0));
    assert!(core.next_video_frame(Instant::now()).is_none());
    assert_eq!(core.video_queue_len(), 0);

    let now = report(&mut core, 0.05);
    assert_eq!(
        core.push_video_frame(frame(0.045, 8)),
        PushOutcome::Accepted
    );
    let selected = core.next_video_frame(now).unwrap();
    assert!(approx(selected.pts, 0.045));
}

#[test]
fn frame_at_eof_is_selectable_until_transport_ends() {
    let mut core = new_core(VideoQueueLimits::default());
    let now = report(&mut core, 0.1);
    assert_eq!(core.push_video_frame(frame(0.1, 8)), PushOutcome::Accepted);
    let selected = core.next_video_frame(now).unwrap();
    assert!(approx(selected.pts, 0.1));

    core.command(PlaybackCommand::Finish);
    assert_eq!(core.push_video_frame(frame(0.11, 8)), PushOutcome::Accepted);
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
fn video_source_feeds_the_queue_without_copying() {
    let mut source = SyntheticVideoSource::new(16, 16, 24.0).with_duration(2.0);
    let first = source.next_frame().unwrap().unwrap();
    assert_eq!(first.byte_len(), 16 * 16 + 2 * 8 * 8);
    let mut core = new_core(VideoQueueLimits::default());
    assert_eq!(core.push_video_frame(first), PushOutcome::Accepted);
    source.seek(1.0);
    let seeked = source.next_frame().unwrap().unwrap();
    assert!(approx(seeked.pts, 1.0));
    assert_eq!(core.push_video_frame(seeked), PushOutcome::Accepted);
    assert_eq!(core.video_queue_len(), 2);
}

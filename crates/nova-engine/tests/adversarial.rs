//! Independent adversarial tests (42 cases), restored from the 331411e suite.
//! Public API only. Only `MarkSeeked` call sites and the `SeekRequested`
//! pattern were adapted to the generation-carrying command/event shapes.
//! Six expectations superseded by later fixes are marked `#[ignore]` with the
//! reason; their assertions are kept verbatim as an audit record.

use nova_engine::clock::{frame_action, FRAME_LATE_LIMIT, PACE_CHECK};
use nova_engine::{
    samples_to_media, Command, Event, FrameAction, FrameMeta, FrameQueue, PlaybackClock,
    PlaybackState, PresentAction, PresentationScheduler, PushOutcome, ReleaseAction, Transport,
};
use std::time::{Duration, Instant};

fn frame(pts: f64, byte_len: usize, generation: u64) -> FrameMeta {
    FrameMeta {
        pts,
        byte_len,
        generation,
    }
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn playing_transport() -> Transport {
    let mut t = Transport::new();
    t.handle(Command::Load { uri: "x".into() });
    t.handle(Command::MarkLoaded);
    assert_eq!(t.state(), PlaybackState::Playing);
    t
}

// ---------------------------------------------------------------- FrameQueue

#[test]
fn fq_exact_fit_and_one_byte_over() {
    let mut q = FrameQueue::new(4, 20);
    assert_eq!(q.push(frame(0.0, 20, 0)), PushOutcome::Accepted);
    assert_eq!(q.bytes(), 20);
    assert_eq!(q.len(), 1);
    // Exactly full: a zero-byte frame still cannot enter.
    assert_eq!(q.push(frame(0.1, 0, 0)), PushOutcome::RejectedFull);
    assert_eq!(q.bytes(), 20);
    assert_eq!(q.len(), 1);

    let mut q = FrameQueue::new(4, 20);
    assert_eq!(q.push(frame(0.0, 21, 0)), PushOutcome::RejectedOversize);
    assert_eq!(q.len(), 0);
    assert_eq!(q.bytes(), 0);
}

#[test]
fn fq_zero_max_frames_and_zero_max_bytes() {
    let mut no_frames = FrameQueue::new(0, 1024);
    assert!(no_frames.is_full());
    assert_eq!(no_frames.push(frame(0.0, 0, 0)), PushOutcome::RejectedFull);
    assert_eq!(no_frames.len(), 0);
    assert_eq!(no_frames.bytes(), 0);

    let mut no_bytes = FrameQueue::new(10, 0);
    assert!(no_bytes.is_full());
    assert_eq!(no_bytes.push(frame(0.0, 0, 0)), PushOutcome::RejectedFull);
    assert_eq!(
        no_bytes.push(frame(0.0, 1, 0)),
        PushOutcome::RejectedOversize
    );
    assert_eq!(no_bytes.len(), 0);
    assert_eq!(no_bytes.bytes(), 0);
}

#[test]
fn fq_stale_generation_rejected_without_mutation() {
    let mut q = FrameQueue::new(10, 1024);
    assert_eq!(q.push(frame(0.0, 10, 0)), PushOutcome::Accepted);
    q.advance_generation();
    assert_eq!(q.generation(), 1);
    assert!(q.is_empty());
    assert_eq!(q.bytes(), 0);

    assert_eq!(q.push(frame(1.0, 10, 0)), PushOutcome::RejectedStale);
    // Also reject a "future" generation, not just an old one.
    assert_eq!(q.push(frame(1.0, 10, 2)), PushOutcome::RejectedStale);
    assert_eq!(q.len(), 0);
    assert_eq!(q.bytes(), 0);

    assert_eq!(q.push(frame(1.0, 10, 1)), PushOutcome::Accepted);
    assert_eq!(q.len(), 1);
    assert_eq!(q.bytes(), 10);
}

#[test]
fn fq_accounting_after_drop_select_clear_advance() {
    let mut q = FrameQueue::new(10, 1000);
    // Unsorted insertion order on purpose.
    assert_eq!(q.push(frame(0.3, 30, 0)), PushOutcome::Accepted);
    assert_eq!(q.push(frame(0.1, 10, 0)), PushOutcome::Accepted);
    assert_eq!(q.push(frame(0.2, 20, 0)), PushOutcome::Accepted);
    assert_eq!(q.bytes(), 60);

    // drop_stale removes only strictly older frames.
    assert_eq!(q.drop_stale(0.15), 1);
    assert_eq!(q.len(), 2);
    assert_eq!(q.bytes(), 50);

    // Newest due is 0.2 even though 0.3 was pushed first; 0.3 is future-retained.
    let selected = q.select_due(0.25).unwrap();
    assert_eq!(selected.pts, 0.2);
    assert_eq!(q.len(), 1);
    assert_eq!(q.bytes(), 30);
    assert_eq!(q.frames()[0].pts, 0.3);

    q.clear();
    assert!(q.is_empty());
    assert_eq!(q.bytes(), 0);
    assert_eq!(q.generation(), 0);

    q.advance_generation();
    assert_eq!(q.generation(), 1);
    assert!(q.is_empty());
    assert_eq!(q.bytes(), 0);
}

#[test]
fn fq_byte_sum_overflow_rejected_without_mutation() {
    let mut q = FrameQueue::new(4, usize::MAX);
    assert_eq!(q.push(frame(0.0, usize::MAX - 1, 0)), PushOutcome::Accepted);
    assert_eq!(q.bytes(), usize::MAX - 1);
    assert_eq!(q.push(frame(1.0, 2, 0)), PushOutcome::RejectedFull);
    assert_eq!(q.len(), 1);
    assert_eq!(q.bytes(), usize::MAX - 1);
    // Filling the last byte works; a zero-byte frame then cannot enter.
    assert_eq!(q.push(frame(1.0, 1, 0)), PushOutcome::Accepted);
    assert_eq!(q.bytes(), usize::MAX);
    assert_eq!(q.push(frame(2.0, 0, 0)), PushOutcome::RejectedFull);
}

#[test]
fn fq_newest_due_and_future_retention() {
    let mut q = FrameQueue::new(10, 1024);
    for (pts, bytes) in [(0.3, 30), (0.1, 10), (0.2, 20)] {
        assert_eq!(q.push(frame(pts, bytes, 0)), PushOutcome::Accepted);
    }
    assert!(q.select_due(0.05).is_none());
    assert_eq!(q.len(), 3);
    assert_eq!(q.bytes(), 60);

    let f = q.select_due(0.15).unwrap();
    assert_eq!(f.pts, 0.1);
    assert_eq!(q.len(), 2); // 0.2 and 0.3 retained
    assert_eq!(q.bytes(), 50);

    let f = q.select_due(0.25).unwrap();
    assert_eq!(f.pts, 0.2);
    assert_eq!(q.len(), 1);
    assert_eq!(q.bytes(), 30);
    assert_eq!(q.frames()[0].pts, 0.3);
}

// Superseded: push now rejects non-finite PTS as RejectedInvalid (see the
// fresh suite's fq_nonfinite_pts_rejected_without_mutation). The old
// expectation "NaN-PTS frame cannot be dropped; queue is permanently wedged"
// was replaced by a validation-at-the-boundary rule, not rewritten here.
#[test]
#[ignore = "superseded: NaN PTS is rejected on push, not accepted"]
fn fq_nan_pts_frame_is_not_wedged() {
    // A NaN PTS is accepted by push (no validation), never selected, and never
    // removed by drop_stale or select_due, so it permanently occupies a slot.
    let mut q = FrameQueue::new(1, 1024);
    assert_eq!(q.push(frame(f64::NAN, 10, 0)), PushOutcome::Accepted);
    assert_eq!(q.push(frame(1.0, 10, 0)), PushOutcome::RejectedFull);
    assert!(q.select_due(f64::INFINITY).is_none());
    assert_eq!(
        q.drop_stale(f64::INFINITY),
        1,
        "NaN-PTS frame cannot be dropped; queue is permanently wedged"
    );
    assert!(q.is_empty());
}

// ----------------------------------------------------------------- Transport

#[test]
fn tr_seek_from_playing_completes_playing() {
    let mut t = playing_transport();
    let ev = t.handle(Command::Seek {
        position_seconds: 5.0,
    });
    assert_eq!(t.state(), PlaybackState::Seeking);
    assert_eq!(t.seek_target(), Some(5.0));
    assert_eq!(
        ev,
        vec![
            Event::StateChanged(PlaybackState::Seeking),
            Event::SeekRequested(5.0, t.seek_generation())
        ]
    );
    let ev = t.handle(Command::MarkSeeked {
        generation: t.seek_generation(),
    });
    assert_eq!(t.state(), PlaybackState::Playing);
    assert_eq!(t.seek_target(), None);
    assert_eq!(
        ev,
        vec![
            Event::StateChanged(PlaybackState::Playing),
            Event::SeekCompleted
        ]
    );
}

#[test]
fn tr_seek_from_paused_completes_paused() {
    let mut t = playing_transport();
    t.handle(Command::Pause);
    t.handle(Command::Seek {
        position_seconds: 2.0,
    });
    assert_eq!(t.state(), PlaybackState::Seeking);
    t.handle(Command::MarkSeeked {
        generation: t.seek_generation(),
    });
    assert_eq!(t.state(), PlaybackState::Paused);
    assert_eq!(t.seek_target(), None);
}

#[test]
fn tr_pause_during_seeking_completes_paused() {
    let mut t = playing_transport();
    t.handle(Command::Seek {
        position_seconds: 2.0,
    });
    t.handle(Command::Pause);
    assert_eq!(t.state(), PlaybackState::Paused);
    t.handle(Command::MarkSeeked {
        generation: t.seek_generation(),
    });
    assert_eq!(t.state(), PlaybackState::Paused);
}

#[test]
fn tr_two_seeks_while_paused_preserve_paused_intent() {
    let mut t = playing_transport();
    t.handle(Command::Pause);
    t.handle(Command::Seek {
        position_seconds: 1.0,
    });
    t.handle(Command::Seek {
        position_seconds: 2.0,
    });
    assert_eq!(t.state(), PlaybackState::Seeking);
    t.handle(Command::MarkSeeked {
        generation: t.seek_generation(),
    });
    assert_eq!(
        t.state(),
        PlaybackState::Paused,
        "second seek while paused dropped the paused-after-seek intent"
    );
}

#[test]
fn tr_play_during_seeking_leaves_consistent_state() {
    let mut t = playing_transport();
    t.handle(Command::Seek {
        position_seconds: 2.0,
    });
    t.handle(Command::Play);
    assert_eq!(t.state(), PlaybackState::Playing);
    assert_eq!(
        t.seek_target(),
        None,
        "Play during Seeking left a live seek target while state is Playing"
    );
}

#[test]
fn tr_mark_ended_during_seeking_is_not_resurrected_by_late_seek_completion() {
    let mut t = playing_transport();
    t.handle(Command::Seek {
        position_seconds: 2.0,
    });
    let generation = t.seek_generation();
    t.handle(Command::MarkEnded);
    assert_eq!(t.state(), PlaybackState::Ended);
    // A late async seek completion must not overwrite the terminal state.
    t.handle(Command::MarkSeeked { generation });
    assert_eq!(
        t.state(),
        PlaybackState::Ended,
        "late MarkSeeked resurrected playback after MarkEnded"
    );
}

#[test]
fn tr_load_during_seeking_clears_target() {
    let mut t = playing_transport();
    t.handle(Command::Seek {
        position_seconds: 2.0,
    });
    let ev = t.handle(Command::Load { uri: "next".into() });
    assert_eq!(t.state(), PlaybackState::Loading);
    assert_eq!(t.seek_target(), None);
    assert_eq!(ev, vec![Event::StateChanged(PlaybackState::Loading)]);
    assert!(t
        .handle(Command::MarkSeeked {
            generation: t.seek_generation(),
        })
        .is_empty());
    assert_eq!(t.state(), PlaybackState::Loading);
}

#[test]
fn tr_failed_is_sticky_for_every_command_except_load() {
    let mut t = playing_transport();
    t.handle(Command::MarkFailed { code: 9 });
    assert_eq!(t.state(), PlaybackState::Failed);

    let commands = vec![
        Command::Play,
        Command::Pause,
        Command::Seek {
            position_seconds: 1.0,
        },
        Command::SetSpeed(2.0),
        Command::SetVolume(0.5),
        Command::MarkLoaded,
        Command::MarkSeeked { generation: 0 },
        Command::MarkEnded,
        Command::MarkFailed { code: 10 },
    ];
    for cmd in commands {
        let ev = t.handle(cmd);
        assert!(
            ev.is_empty(),
            "Failed emitted events for a non-Load command"
        );
        assert_eq!(t.state(), PlaybackState::Failed);
        assert_eq!(t.seek_target(), None);
    }

    let ev = t.handle(Command::Load {
        uri: "recover".into(),
    });
    assert_eq!(t.state(), PlaybackState::Loading);
    assert_eq!(ev, vec![Event::StateChanged(PlaybackState::Loading)]);
}

#[test]
fn tr_mark_seeked_with_no_target_is_noop() {
    let mut t = playing_transport();
    let before = t.state();
    assert!(t.handle(Command::MarkSeeked { generation: 0 }).is_empty());
    assert_eq!(t.state(), before);
    assert_eq!(t.seek_target(), None);

    let mut loading = Transport::new();
    assert!(loading
        .handle(Command::MarkSeeked { generation: 0 })
        .is_empty());
    assert_eq!(loading.state(), PlaybackState::Loading);
}

#[test]
fn tr_mark_loaded_during_seeking_still_emits_loaded() {
    // A seek is issued while loading (startup seek / resume race). MarkLoaded
    // only fires from Loading, so the Loaded event is lost.
    let mut t = Transport::new();
    t.handle(Command::Load { uri: "x".into() });
    t.handle(Command::Seek {
        position_seconds: 5.0,
    });
    assert_eq!(t.state(), PlaybackState::Seeking);
    let ev = t.handle(Command::MarkLoaded);
    assert!(
        ev.contains(&Event::Loaded),
        "MarkLoaded during Seeking emitted no Loaded event: {:?}",
        ev
    );
}

#[test]
fn tr_event_ordering_terminal_events() {
    let mut t = playing_transport();
    assert_eq!(
        t.handle(Command::MarkFailed { code: 7 }),
        vec![
            Event::StateChanged(PlaybackState::Failed),
            Event::Failed { code: 7 }
        ]
    );
    let mut t = playing_transport();
    assert_eq!(
        t.handle(Command::MarkEnded),
        vec![Event::StateChanged(PlaybackState::Ended), Event::Ended]
    );
    let mut t = Transport::new();
    assert_eq!(
        t.handle(Command::MarkLoaded),
        vec![Event::StateChanged(PlaybackState::Playing), Event::Loaded]
    );
}

// ------------------------------------------------------------- PlaybackClock

#[test]
fn clk_pause_resume_round_trip() {
    let t0 = Instant::now();
    let mut c = PlaybackClock::new(t0, 10.0, 1.0, false);
    assert!((c.at(t0 + ms(1000)) - 11.0).abs() < 1e-9);
    c.set_paused(t0 + ms(1000), 11.0, true);
    assert!(c.paused());
    assert!((c.at(t0 + ms(30_000)) - 11.0).abs() < 1e-9);
    c.set_paused(t0 + ms(30_000), 11.0, false);
    assert!(!c.paused());
    assert!((c.at(t0 + ms(31_000)) - 12.0).abs() < 1e-9);
}

#[test]
fn clk_at_is_monotonic_unpaused() {
    let t0 = Instant::now();
    let c = PlaybackClock::new(t0, 2.0, 1.5, false);
    let mut last = c.at(t0.checked_sub(ms(10)).unwrap());
    for i in 0..1000 {
        let now = t0 + Duration::from_millis(i);
        let v = c.at(now);
        assert!(v >= last, "at() decreased at step {i}");
        last = v;
    }
}

#[test]
fn clk_speed_change_preserves_media_at_now() {
    let t0 = Instant::now();
    let mut c = PlaybackClock::new(t0, 0.0, 1.0, false);
    assert!((c.at(t0 + ms(2000)) - 2.0).abs() < 1e-9);
    c.set_speed(t0 + ms(2000), 2.0);
    assert!((c.at(t0 + ms(2000)) - 2.0).abs() < 1e-9);
    assert!((c.at(t0 + ms(3000)) - 4.0).abs() < 1e-9);
    assert_eq!(c.deadline(4.0), Some(t0 + ms(3000)));
}

#[test]
fn clk_rebase_preserves_paused() {
    let t0 = Instant::now();
    let mut c = PlaybackClock::new(t0, 5.0, 1.0, false);
    c.set_paused(t0, 5.0, true);
    c.rebase(t0 + ms(1000), 7.0, 2.0, false);
    assert!(c.paused());
    assert!((c.at(t0 + ms(100_000)) - 7.0).abs() < 1e-9);
    assert_eq!(c.speed(), 2.0);
    c.set_paused(t0 + ms(100_000), 7.0, false);
    assert!((c.at(t0 + ms(101_000)) - 9.0).abs() < 1e-9);
}

#[test]
fn clk_audio_master_advances_from_played_samples_only() {
    let t0 = Instant::now();
    let wall = PlaybackClock::new(t0, 0.0, 1.0, false);
    let audio = PlaybackClock::new(t0, 0.0, 1.0, true);
    assert!(!wall.audio_master());
    assert!(audio.audio_master());
    // ARCHITECTURE.md: audio master advances from played samples only, never
    // appended samples. No played samples were fed, so it must not advance.
    assert!(
        (audio.at(t0 + ms(1000)) - 0.0).abs() < 1e-9,
        "audio-master clock advanced with wall time and zero played samples"
    );
}

#[test]
fn clk_nonfinite_inputs_are_contained() {
    let t0 = Instant::now();
    let c = PlaybackClock::new(t0, f64::NAN, f64::NAN, false);
    assert_eq!(c.speed(), 1.0);
    assert_eq!(c.at(t0), 0.0);
    assert_eq!(c.deadline(f64::NAN), None);
    assert_eq!(c.deadline(f64::INFINITY), None);
    assert_eq!(c.deadline(f64::NEG_INFINITY), None);

    let mut c = PlaybackClock::new(t0, 1.0, 1.0, false);
    c.set_speed(t0, f64::INFINITY);
    assert_eq!(c.speed(), 1.0);
    c.set_speed(t0, 0.0);
    assert_eq!(c.speed(), 1.0);
}

#[test]
fn clk_speed_clamps_to_documented_range() {
    let t0 = Instant::now();
    assert_eq!(PlaybackClock::new(t0, 0.0, 100.0, false).speed(), 16.0);
    assert_eq!(PlaybackClock::new(t0, 0.0, 0.001, false).speed(), 0.05);
    assert_eq!(PlaybackClock::new(t0, 0.0, f64::NAN, false).speed(), 1.0);
}

#[test]
fn clk_huge_finite_pts_does_not_panic() {
    let t0 = Instant::now();
    let c = PlaybackClock::new(t0, 0.0, 1.0, false);
    let d = c.deadline(1e300);
    assert!(
        d.is_none(),
        "1e300 should be unrepresentable, not a deadline"
    );
}

#[test]
fn clk_huge_negative_finite_pts_does_not_panic() {
    let t0 = Instant::now();
    let c = PlaybackClock::new(t0, 0.0, 1.0, false);
    let d = c.deadline(-1e300);
    assert!(
        d.is_none(),
        "-1e300 should be unrepresentable, not a deadline"
    );
}

// Superseded: ARCHITECTURE.md says deadline() returns None for out-of-range
// deltas, and the fresh suite asserts exactly that in
// clock_out_of_instant_range_is_none. Old expectation:
// "finite delta returned None, contradicting 'None only for non-finite deltas'".
#[test]
#[ignore = "superseded: out-of-Instant-range finite pts returns None"]
fn clk_out_of_instant_range_finite_pts_returns_none() {
    let t0 = Instant::now();
    let c = PlaybackClock::new(t0, 0.0, 1.0, false);
    // Largest f64 seconds below u64::MAX; valid for Duration, but adding it to
    // Instant::now() overflows Instant on this platform.
    let secs = 18_446_744_073_709_549_568.0_f64;
    let d = c.deadline(secs);
    assert!(
        d.is_some(),
        "finite delta returned None, contradicting 'None only for non-finite deltas'"
    );
}

#[test]
fn clk_paused_nan_pts_is_dropped() {
    let t0 = Instant::now();
    let mut c = PlaybackClock::new(t0, 0.0, 1.0, false);
    c.set_paused(t0, 0.0, true);
    assert_eq!(
        frame_action(&c, t0, f64::NAN, Duration::ZERO, FRAME_LATE_LIMIT),
        FrameAction::Drop,
        "paused clock turned NaN PTS into an hour-long Wait"
    );
}

#[test]
fn clk_paused_negative_infinity_pts_is_dropped() {
    let t0 = Instant::now();
    let mut c = PlaybackClock::new(t0, 0.0, 1.0, false);
    c.set_paused(t0, 0.0, true);
    assert_eq!(
        frame_action(&c, t0, f64::NEG_INFINITY, Duration::ZERO, FRAME_LATE_LIMIT),
        FrameAction::Drop,
        "paused clock treated -inf PTS as due now and would show it"
    );
}

#[test]
fn clk_frame_action_boundaries() {
    let t0 = Instant::now();
    let c = PlaybackClock::new(t0, 0.0, 1.0, false);
    assert_eq!(
        frame_action(&c, t0, 0.0, ms(10), ms(250)),
        FrameAction::Show
    );
    // 1 s ahead with a 10 ms lead: Wait(990 ms), capped to PACE_CHECK.
    assert_eq!(
        frame_action(&c, t0, 1.0, ms(10), ms(250)),
        FrameAction::Wait(PACE_CHECK)
    );
    // 50 ms ahead with a 10 ms lead: Wait(40 ms), under the cap.
    assert_eq!(
        frame_action(&c, t0, 0.050, ms(10), ms(250)),
        FrameAction::Wait(ms(40))
    );
    assert_eq!(
        frame_action(&c, t0 + ms(300), 0.0, ms(10), ms(250)),
        FrameAction::Drop
    );
    // Exactly at the late limit is still Show, not Drop.
    assert_eq!(
        frame_action(&c, t0 + ms(250), 0.0, Duration::ZERO, ms(250)),
        FrameAction::Show
    );
    assert_eq!(
        frame_action(&c, t0 + ms(251), 0.0, Duration::ZERO, ms(250)),
        FrameAction::Drop
    );
}

#[test]
fn clk_wait_is_capped_by_pace_check() {
    let t0 = Instant::now();
    let c = PlaybackClock::new(t0, 0.0, 1.0, false);
    assert_eq!(
        frame_action(&c, t0, 100.0, Duration::ZERO, FRAME_LATE_LIMIT),
        FrameAction::Wait(PACE_CHECK)
    );
}

// Superseded: rate 0 is now explicitly rejected (samples_to_media returns
// NaN and set_played_samples refuses it). Old expectation:
// "samples_to_media(1, 0, 1.0).is_infinite()".
#[test]
#[ignore = "superseded: sample rate 0 is rejected"]
fn clk_samples_rate_zero_is_not_validated() {
    assert!(samples_to_media(0, 0, 1.0).is_nan());
    assert!(samples_to_media(1, 0, 1.0).is_infinite());
}

// ------------------------------------------------------ PresentationScheduler

#[test]
fn ps_nearest_refresh_half_and_edges() {
    let origin = Instant::now();
    let s = PresentationScheduler::with_origin(origin, ms(16), Duration::ZERO, ms(10));
    assert_eq!(s.nearest_refresh(origin + ms(8)), origin);
    assert_eq!(
        s.nearest_refresh(origin + ms(8) - Duration::from_nanos(1)),
        origin
    );
    assert_eq!(
        s.nearest_refresh(origin + ms(8) + Duration::from_nanos(1)),
        origin + ms(16)
    );
    // Negative exact half rounds toward the earlier refresh (toward -inf).
    let minus_half = origin.checked_sub(ms(8)).unwrap();
    assert_eq!(
        s.nearest_refresh(minus_half),
        origin.checked_sub(ms(16)).unwrap()
    );
    assert_eq!(
        s.nearest_refresh(minus_half + Duration::from_nanos(1)),
        origin
    );
    assert_eq!(
        s.nearest_refresh(minus_half - Duration::from_nanos(1)),
        origin.checked_sub(ms(16)).unwrap()
    );
}

#[test]
fn ps_zero_refresh_period_is_clamped() {
    let origin = Instant::now();
    let s = PresentationScheduler::with_origin(origin, Duration::ZERO, Duration::ZERO, ms(10));
    assert!(s.refresh_period() > Duration::ZERO);
    assert_eq!(s.refresh_period(), Duration::from_nanos(1));
    assert_eq!(s.present_at(origin), origin);
}

#[test]
fn ps_release_lead_larger_than_period() {
    let origin = Instant::now();
    let s = PresentationScheduler::with_origin(origin, ms(16), ms(40), ms(10));
    let deadline = origin + ms(32);
    let present = s.present_at(deadline);
    let release = s.release_at(deadline);
    assert_eq!(present, origin + ms(32));
    assert_eq!(release, present - ms(40));
    assert_eq!(s.release_decision(origin, deadline), ReleaseAction::Release);
    assert_eq!(
        s.release_decision(release - Duration::from_nanos(1), deadline),
        ReleaseAction::WaitUntil(release)
    );
}

#[test]
fn ps_present_decision_before_at_after_present_at() {
    let origin = Instant::now();
    let s = PresentationScheduler::with_origin(origin, ms(16), ms(2), ms(10));
    let deadline = origin + ms(25);
    let present = s.present_at(deadline);
    assert_eq!(present, origin + ms(32));
    assert_eq!(
        s.present_decision(present - Duration::from_nanos(1), deadline),
        PresentAction::WaitUntil(present)
    );
    assert_eq!(
        s.present_decision(present, deadline),
        PresentAction::Present
    );
    assert_eq!(
        s.present_decision(present + ms(1), deadline),
        PresentAction::Present
    );
}

// Superseded: the drop boundary is measured from present_at(deadline), not
// from deadline. Here deadline+late_drop (20ms) precedes present+late_drop
// (26ms), so the frame is still Present. Old expectation:
// "s.present_decision(boundary, deadline) == Drop" for boundary = deadline+10ms.
// The fresh suite's presentation_drop_boundary_at_present_plus_late is the
// current contract.
#[test]
#[ignore = "superseded: drop boundary is present_at + late_drop"]
fn ps_late_drop_exact_boundary() {
    let origin = Instant::now();
    let s = PresentationScheduler::with_origin(origin, ms(16), Duration::ZERO, ms(10));
    let deadline = origin + ms(10);
    let boundary = deadline + ms(10);
    assert_eq!(
        s.present_decision(boundary, deadline),
        PresentAction::Present
    );
    assert_eq!(
        s.present_decision(boundary + Duration::from_nanos(1), deadline),
        PresentAction::Drop
    );
    assert_eq!(
        s.release_decision(boundary, deadline),
        ReleaseAction::Release
    );
    assert_eq!(
        s.release_decision(boundary + Duration::from_nanos(1), deadline),
        ReleaseAction::Drop
    );
}

#[test]
fn ps_wait_rule_holds_when_now_before_release() {
    // ARCHITECTURE.md: "Wait occurs when now < release_at(deadline)."
    // With zero late_drop, a frame just past its PTS is still before the next
    // refresh, but the drop rule wins. These two stated rules conflict.
    let origin = Instant::now();
    let s = PresentationScheduler::with_origin(origin, ms(16), Duration::ZERO, Duration::ZERO);
    let deadline = origin + ms(9);
    let now = deadline + Duration::from_nanos(1);
    let release = s.release_at(deadline);
    assert!(now < release);
    assert_eq!(
        s.release_decision(now, deadline),
        ReleaseAction::WaitUntil(release),
        "now is before release_at but the scheduler dropped the frame"
    );
}

// Superseded by the documented (0, 1s] refresh-period clamp. A 584-year
// requested period is treated as 1s, so a 1168-year deadline is not a
// boundary. Old expectation: "nearest_refresh truncated the i128 nanosecond
// result into u64"; the fresh suite's
// presentation_non_boundary_huge_input_still_snaps is the current contract.
#[test]
#[ignore = "superseded: refresh_period is clamped to 1s"]
fn ps_huge_refresh_period_does_not_truncate() {
    let origin = Instant::now();
    let period = Duration::from_nanos(u64::MAX);
    let s = PresentationScheduler::with_origin(origin, period, Duration::ZERO, ms(10));
    let two_periods = period.checked_mul(2).unwrap();
    let deadline = origin.checked_add(two_periods).unwrap();
    assert_eq!(
        s.nearest_refresh(deadline),
        deadline,
        "nearest_refresh truncated the i128 nanosecond result into u64"
    );
}

// Superseded: drop is measured from present_at + late_drop, so with zero
// late_drop a frame still before present_at is waited for, not dropped.
// Old expectation: "the frame is dropped while present_at is still in the
// future"; the fresh suite's presentation_late_drop_measured_from_present
// asserts WaitUntil instead.
#[test]
#[ignore = "superseded: drop is measured from present_at"]
fn ps_late_drop_can_precede_scheduled_present() {
    // Documents the same conflict through present_decision: the frame is
    // dropped while present_at is still in the future.
    let origin = Instant::now();
    let s = PresentationScheduler::with_origin(origin, ms(16), Duration::ZERO, Duration::ZERO);
    let deadline = origin + ms(9);
    let present = s.present_at(deadline);
    assert_eq!(present, origin + ms(16));
    let now = deadline + Duration::from_nanos(1);
    assert!(now < present);
    assert_eq!(s.present_decision(now, deadline), PresentAction::Drop);
}

#[test]
fn ps_present_decision_before_origin() {
    let origin = Instant::now();
    let s = PresentationScheduler::with_origin(origin, ms(16), Duration::ZERO, ms(10));
    let before = origin - ms(5);
    let deadline = origin - ms(2);
    // -2 ms rounds to the origin refresh.
    assert_eq!(s.nearest_refresh(deadline), origin);
    assert_eq!(
        s.present_decision(before, deadline),
        PresentAction::WaitUntil(origin)
    );
    assert_eq!(s.present_decision(origin, deadline), PresentAction::Present);
}

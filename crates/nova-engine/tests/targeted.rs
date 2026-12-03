//! The four cases that failed against cec7349, restored from the fresh
//! independent suite. Only the `transport_generation_not_reused_after_load`
//! preconditions that documented the old bug were changed to assert the
//! monotonic-generation contract; the test's assertions are unchanged.

use nova_engine::{Command, PlaybackState, PresentationScheduler, Transport};
use std::time::{Duration, Instant};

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

#[test]
fn audio_rebase_after_counter_reset_still_advances() {
    let t0 = Instant::now();
    let mut c = nova_engine::PlaybackClock::new(t0, 0.0, 1.0, true);
    assert!(c.set_played_samples(t0 + ms(1000), 48_000, 48_000));
    c.rebase(t0 + ms(2000), 100.0, 1.0, true);
    assert!((c.at(t0 + ms(2000)) - 100.0).abs() < 1e-9);

    // The audio pipeline restarts after a seek and reports from zero again.
    assert!(
        c.set_played_samples(t0 + ms(3000), 0, 48_000),
        "zero sample count after a seek was rejected"
    );
    assert!((c.at(t0 + ms(3000)) - 100.0).abs() < 1e-9);
    assert!(c.set_played_samples(t0 + ms(4000), 48_000, 48_000));
    assert!(
        (c.at(t0 + ms(4000)) - 101.0).abs() < 1e-9,
        "media after 48k reset samples is {} instead of 101.0",
        c.at(t0 + ms(4000))
    );
}

#[test]
fn transport_generation_not_reused_after_load() {
    let mut t = playing_transport();
    t.handle(Command::Seek {
        position_seconds: 1.0,
    });
    let old = t.seek_generation();
    t.handle(Command::Load { uri: "next".into() });
    // Old suite precondition `assert_eq!(t.seek_generation(), 0)` documented
    // the bug; Load now advances the epoch instead.
    assert!(t.seek_generation() > old, "Load must advance the epoch");
    t.handle(Command::MarkLoaded);
    t.handle(Command::Seek {
        position_seconds: 2.0,
    });
    let new = t.seek_generation();
    assert!(new > old, "seek generation was reused after Load");
    let ev = t.handle(Command::MarkSeeked { generation: old });
    assert_eq!(t.state(), PlaybackState::Seeking);
    assert_eq!(t.seek_target(), Some(2.0));
    assert!(ev.is_empty(), "pre-Load completion emitted {ev:?}");
}

#[test]
fn transport_mark_loaded_after_ended_before_load_is_ignored() {
    let mut t = Transport::new();
    t.handle(Command::Load { uri: "x".into() });
    t.handle(Command::Seek {
        position_seconds: 1.0,
    });
    t.handle(Command::MarkEnded);
    let ev = t.handle(Command::MarkLoaded);
    assert_eq!(t.state(), PlaybackState::Ended);
    assert!(
        ev.is_empty(),
        "late load completion emitted {ev:?} while Ended"
    );
}

#[test]
fn presentation_non_boundary_huge_input_still_snaps() {
    let origin = Instant::now();
    let period = Duration::from_nanos(u64::MAX);
    let s = PresentationScheduler::with_origin(origin, period, Duration::ZERO, ms(10));
    assert_eq!(s.refresh_period(), Duration::from_secs(1));
    let two = period.checked_mul(2).unwrap();
    let deadline = origin
        .checked_add(two)
        .unwrap()
        .checked_add(Duration::from_nanos(1))
        .unwrap();
    let nearest = s.nearest_refresh(deadline);
    let delta = nearest.duration_since(origin).as_nanos();
    assert_eq!(
        delta % 1_000_000_000,
        0,
        "nearest_refresh returned a non-boundary instant"
    );
}

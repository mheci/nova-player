//! Presentation scheduling against a display refresh.

use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseAction {
    Release,
    WaitUntil(Instant),
    Drop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentAction {
    Present,
    WaitUntil(Instant),
    Drop,
}

#[derive(Debug, Clone, Copy)]
pub struct PresentationScheduler {
    origin: Instant,
    refresh_period: Duration,
    pre_present_lead: Duration,
    late_drop: Duration,
}

impl PresentationScheduler {
    pub fn new(refresh_period: Duration, pre_present_lead: Duration, late_drop: Duration) -> Self {
        Self::with_origin(Instant::now(), refresh_period, pre_present_lead, late_drop)
    }

    pub fn with_origin(
        origin: Instant,
        refresh_period: Duration,
        pre_present_lead: Duration,
        late_drop: Duration,
    ) -> Self {
        let refresh_period = if refresh_period.is_zero() {
            Duration::from_nanos(1)
        } else if refresh_period > Duration::from_secs(1) {
            Duration::from_secs(1)
        } else {
            refresh_period
        };
        Self {
            origin,
            refresh_period,
            pre_present_lead,
            late_drop,
        }
    }

    pub fn refresh_period(&self) -> Duration {
        self.refresh_period
    }

    pub fn pre_present_lead(&self) -> Duration {
        self.pre_present_lead
    }

    pub fn late_drop(&self) -> Duration {
        self.late_drop
    }

    pub fn origin(&self) -> Instant {
        self.origin
    }

    /// Build a `Duration` from i128 nanoseconds without truncating to u64.
    /// Returns `None` when the value exceeds `Duration`'s representable range.
    fn duration_from_nanos(nanos: i128) -> Option<Duration> {
        if nanos < 0 {
            return None;
        }
        let secs = nanos / 1_000_000_000;
        if secs > i128::from(u64::MAX) {
            return None;
        }
        Some(Duration::new(secs as u64, (nanos % 1_000_000_000) as u32))
    }

    /// Snap `instant` to the nearest refresh boundary. Computation is i128 so
    /// inputs beyond u64 nanoseconds still snap. If the boundary is outside
    /// `Duration`/`Instant` range, the input is returned unchanged.
    pub fn nearest_refresh(&self, instant: Instant) -> Instant {
        let period = self.refresh_period.as_nanos() as i128;
        let delta = if instant >= self.origin {
            instant.duration_since(self.origin).as_nanos() as i128
        } else {
            -(self.origin.duration_since(instant).as_nanos() as i128)
        };
        let q = delta.div_euclid(period);
        let rem = delta.rem_euclid(period);
        let nearest_q = if rem * 2 > period { q + 1 } else { q };
        let nearest_delta = nearest_q * period;
        // If the instant is already on a refresh boundary, return it directly.
        if nearest_delta == delta {
            return instant;
        }
        if nearest_delta >= 0 {
            match Self::duration_from_nanos(nearest_delta) {
                Some(d) => self.origin.checked_add(d).unwrap_or(instant),
                None => instant,
            }
        } else {
            match Self::duration_from_nanos(-nearest_delta) {
                Some(d) => self.origin.checked_sub(d).unwrap_or(instant),
                None => instant,
            }
        }
    }

    /// Earliest instant the engine may hand the frame to the renderer.
    pub fn release_at(&self, deadline: Instant) -> Instant {
        let present = self.present_at(deadline);
        present
            .checked_sub(self.pre_present_lead)
            .unwrap_or(present)
    }

    /// Instant at which the renderer may present the frame.
    pub fn present_at(&self, deadline: Instant) -> Instant {
        self.nearest_refresh(deadline)
    }

    /// Release decision: whether the frame may be handed to the renderer now.
    pub fn release_decision(&self, now: Instant, deadline: Instant) -> ReleaseAction {
        let present = self.present_at(deadline);
        let late_deadline = present.checked_add(self.late_drop).unwrap_or(present);
        if now > late_deadline {
            return ReleaseAction::Drop;
        }
        let target = self.nearest_refresh(deadline);
        let release = target.checked_sub(self.pre_present_lead).unwrap_or(target);
        if now < release {
            ReleaseAction::WaitUntil(release)
        } else {
            ReleaseAction::Release
        }
    }

    /// Present decision: a renderer must never present before `present_at`.
    pub fn present_decision(&self, now: Instant, deadline: Instant) -> PresentAction {
        let present = self.present_at(deadline);
        let late_deadline = present.checked_add(self.late_drop).unwrap_or(present);
        if now > late_deadline {
            return PresentAction::Drop;
        }
        let present = self.present_at(deadline);
        if now < present {
            PresentAction::WaitUntil(present)
        } else {
            PresentAction::Present
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_when_too_early() {
        let origin = Instant::now();
        let sched = PresentationScheduler::with_origin(
            origin,
            Duration::from_millis(16),
            Duration::from_millis(2),
            Duration::from_millis(10),
        );
        let now = origin;
        let deadline = origin + Duration::from_millis(100);
        match sched.release_decision(now, deadline) {
            ReleaseAction::WaitUntil(t) => assert!(t > now),
            other => panic!("expected wait, got {:?}", other),
        }
    }

    #[test]
    fn present_within_lead() {
        let origin = Instant::now();
        let sched = PresentationScheduler::with_origin(
            origin,
            Duration::from_millis(16),
            Duration::from_millis(4),
            Duration::from_millis(10),
        );
        let deadline = origin + Duration::from_millis(32);
        let target = sched.nearest_refresh(deadline);
        let now = target
            .checked_sub(Duration::from_millis(1))
            .unwrap_or(target);
        assert_eq!(
            sched.release_decision(now, deadline),
            ReleaseAction::Release
        );
    }

    #[test]
    fn drop_when_late() {
        let origin = Instant::now();
        let sched = PresentationScheduler::with_origin(
            origin,
            Duration::from_millis(16),
            Duration::from_millis(2),
            Duration::from_millis(10),
        );
        let deadline = origin + Duration::from_millis(10);
        let now = deadline + Duration::from_millis(20);
        assert_eq!(sched.release_decision(now, deadline), ReleaseAction::Drop);
    }

    #[test]
    fn nearest_refresh_rounds() {
        let origin = Instant::now();
        let sched = PresentationScheduler::with_origin(
            origin,
            Duration::from_millis(16),
            Duration::ZERO,
            Duration::from_millis(10),
        );
        assert_eq!(
            sched.nearest_refresh(origin + Duration::from_millis(8)),
            origin
        );
        assert_eq!(
            sched.nearest_refresh(origin + Duration::from_millis(12)),
            origin + Duration::from_millis(16)
        );
    }

    #[test]
    fn deterministic_phase_origin() {
        let origin = Instant::now();
        let a = PresentationScheduler::with_origin(
            origin,
            Duration::from_millis(16),
            Duration::ZERO,
            Duration::from_millis(10),
        );
        let b = PresentationScheduler::with_origin(
            origin,
            Duration::from_millis(16),
            Duration::ZERO,
            Duration::from_millis(10),
        );
        assert_eq!(
            a.nearest_refresh(origin + Duration::from_millis(5)),
            b.nearest_refresh(origin + Duration::from_millis(5))
        );
    }

    #[test]
    fn present_decision_waits_until_refresh() {
        let origin = Instant::now();
        let sched = PresentationScheduler::with_origin(
            origin,
            Duration::from_millis(16),
            Duration::from_millis(2),
            Duration::from_millis(10),
        );
        let deadline = origin + Duration::from_millis(24);
        let present = sched.present_at(deadline);
        let one_ns_before = present
            .checked_sub(Duration::from_nanos(1))
            .unwrap_or(present);
        assert_eq!(
            sched.present_decision(one_ns_before, deadline),
            PresentAction::WaitUntil(present)
        );
        assert_eq!(
            sched.present_decision(present, deadline),
            PresentAction::Present
        );
    }

    #[test]
    fn exact_half_period_rounds_down() {
        let origin = Instant::now();
        let sched = PresentationScheduler::with_origin(
            origin,
            Duration::from_millis(16),
            Duration::ZERO,
            Duration::from_millis(10),
        );
        let deadline = origin + Duration::from_millis(8);
        assert_eq!(sched.present_at(deadline), origin);
    }

    #[test]
    fn lead_larger_than_period() {
        let origin = Instant::now();
        let sched = PresentationScheduler::with_origin(
            origin,
            Duration::from_millis(16),
            Duration::from_millis(40),
            Duration::from_millis(10),
        );
        let deadline = origin + Duration::from_millis(32);
        assert!(sched.release_at(deadline) < sched.present_at(deadline));
    }

    #[test]
    fn present_decision_before_origin() {
        let origin = Instant::now();
        let sched = PresentationScheduler::with_origin(
            origin,
            Duration::from_millis(16),
            Duration::ZERO,
            Duration::from_millis(10),
        );
        let before = origin
            .checked_sub(Duration::from_millis(5))
            .unwrap_or(origin);
        let deadline = origin
            .checked_sub(Duration::from_millis(2))
            .unwrap_or(origin);
        assert_eq!(
            sched.present_decision(before, deadline),
            PresentAction::WaitUntil(origin)
        );
        assert_eq!(
            sched.present_decision(origin, deadline),
            PresentAction::Present
        );
    }

    #[test]
    fn nearest_refresh_non_boundary_beyond_u64_nanos() {
        let origin = Instant::now();
        let sched = PresentationScheduler::with_origin(
            origin,
            Duration::from_millis(16),
            Duration::ZERO,
            Duration::from_millis(10),
        );
        // 2 * u64::MAX nanoseconds plus one: beyond the u64 nanosecond range.
        let huge = Duration::new(36_893_488_147, 419_103_230) + Duration::from_nanos(1);
        let deadline = origin.checked_add(huge).unwrap();
        let nearest = sched.nearest_refresh(deadline);
        let boundary = nearest.duration_since(origin).as_nanos();
        let input = deadline.duration_since(origin).as_nanos();
        assert_ne!(nearest, deadline, "must snap, not return the input");
        assert_eq!(boundary % 16_000_000, 0);
        assert!((boundary as i128 - input as i128).abs() <= 8_000_000);
    }

    #[test]
    fn present_decision_late_drop() {
        let origin = Instant::now();
        let sched = PresentationScheduler::with_origin(
            origin,
            Duration::from_millis(16),
            Duration::ZERO,
            Duration::from_millis(10),
        );
        let deadline = origin + Duration::from_millis(10);
        let late = deadline + Duration::from_millis(20);
        assert_eq!(sched.present_decision(late, deadline), PresentAction::Drop);
    }

    #[test]
    fn late_drop_zero() {
        let origin = Instant::now();
        let sched = PresentationScheduler::with_origin(
            origin,
            Duration::from_millis(16),
            Duration::ZERO,
            Duration::ZERO,
        );
        let deadline = origin + Duration::from_millis(10);
        let present = sched.present_at(deadline);
        let now = present + Duration::from_nanos(1);
        assert_eq!(sched.release_decision(now, deadline), ReleaseAction::Drop);
    }
}

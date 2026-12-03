//! Presentation scheduling against a display refresh.

use std::time::{Duration, Instant};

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
        if nearest_delta >= 0 {
            self.origin + Duration::from_nanos(nearest_delta as u64)
        } else {
            self.origin - Duration::from_nanos((-nearest_delta) as u64)
        }
    }

    pub fn decide(&self, now: Instant, deadline: Instant) -> PresentAction {
        let late_deadline = deadline.checked_add(self.late_drop).unwrap_or(deadline);
        if now > late_deadline {
            return PresentAction::Drop;
        }
        let target = self.nearest_refresh(deadline);
        let release = target.checked_sub(self.pre_present_lead).unwrap_or(target);
        if now < release {
            PresentAction::WaitUntil(release)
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
        match sched.decide(now, deadline) {
            PresentAction::WaitUntil(t) => assert!(t > now),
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
        assert_eq!(sched.decide(now, deadline), PresentAction::Present);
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
        assert_eq!(sched.decide(now, deadline), PresentAction::Drop);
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
}

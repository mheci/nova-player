//! Redraw gate for native video.
//!
//! GPUI redraws on every compositor tick when a view asks for the next
//! animation frame. Native video only changes when its decoder emits a frame,
//! so this module keeps one lightweight vsync callback armed and notifies the
//! view only when the frame counter moved (plus a slow watchdog for EOF and
//! stalls). Presentation then follows the content cadence, which is what a VRR
//! panel tracks, and a 24 fps film no longer costs a full GPU redraw per vsync.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{EntityId, Window};

/// How often to force a redraw when the decoder is silent (EOF, network stall)
/// so UI logic still runs and playback can advance.
const WATCHDOG: Duration = Duration::from_millis(100);

#[derive(Default)]
pub struct FramePump {
    seen: Arc<AtomicU64>,
    live: Arc<AtomicBool>,
    armed: Arc<AtomicBool>,
    /// Bumped when playback closes so callbacks queued for the old decoder
    /// cannot keep owning the pump for the next one.
    epoch: Arc<AtomicU64>,
}

impl FramePump {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record the counter snapshot this render consumed. Any frame that lands
    /// after the snapshot notifies the view on the next compositor tick.
    pub fn observe(&self, sent: u64) {
        self.seen.store(sent, Ordering::Release);
    }

    /// Stop the pump (paused or no native playback). A queued callback exits.
    pub fn detach(&self) {
        self.live.store(false, Ordering::Release);
    }

    /// Playback closed: detach and invalidate every callback still queued for
    /// the previous decoder and frame counter.
    pub fn reset(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
        self.armed.store(false, Ordering::Release);
        self.live.store(false, Ordering::Release);
    }

    /// Arm exactly one callback; later renders while it is armed are no-ops.
    pub fn ensure_armed(&self, window: &mut Window, counter: Arc<AtomicU64>) {
        self.live.store(true, Ordering::Release);
        if self.armed.swap(true, Ordering::AcqRel) {
            return;
        }
        let epoch = self.epoch.load(Ordering::Acquire);
        let entity = window.current_view();
        arm(
            window,
            entity,
            counter,
            epoch,
            self.seen.clone(),
            self.live.clone(),
            self.armed.clone(),
            self.epoch.clone(),
            Instant::now(),
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn arm(
    window: &mut Window,
    entity: EntityId,
    counter: Arc<AtomicU64>,
    epoch: u64,
    seen: Arc<AtomicU64>,
    live: Arc<AtomicBool>,
    armed: Arc<AtomicBool>,
    current_epoch: Arc<AtomicU64>,
    last_redraw: Instant,
) {
    window.on_next_frame(move |window, cx| {
        // A newer playback owns the pump now; leave `armed` alone for the
        // callback that replaced this one.
        if current_epoch.load(Ordering::Acquire) != epoch {
            return;
        }
        if !live.load(Ordering::Acquire) {
            armed.store(false, Ordering::Release);
            return;
        }
        let now = Instant::now();
        if redraw_due(
            counter.load(Ordering::Acquire),
            seen.load(Ordering::Acquire),
            now.saturating_duration_since(last_redraw),
        ) {
            armed.store(false, Ordering::Release);
            cx.notify(entity);
            return;
        }
        arm(
            window,
            entity,
            counter.clone(),
            epoch,
            seen.clone(),
            live.clone(),
            armed.clone(),
            current_epoch.clone(),
            last_redraw,
        );
    });
}

fn redraw_due(sent: u64, seen: u64, since_wake: Duration) -> bool {
    sent != seen || since_wake >= WATCHDOG
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redraws_follow_frames_and_a_slow_watchdog() {
        assert!(redraw_due(2, 1, Duration::ZERO));
        assert!(!redraw_due(1, 1, Duration::from_millis(99)));
        assert!(redraw_due(1, 1, WATCHDOG));
    }
}

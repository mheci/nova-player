//! Pure-Rust atomic timeline state machine coordinating D3D11 decoder writes
//! and D3D12/wgpu shader reads on a shared surface.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::BridgeError;

/// Monotonic timeline shared by the decoder (D3D11) and the sampler (D3D12).
///
/// `decode` is the last value signalled after a decoder write; `gpu` is the
/// last value signalled after wgpu sampling. `released` records the GPU value
/// the decoder has observed through `wait_for_gpu`, so a decoder write cannot
/// start while the GPU still owns the surface.
#[derive(Debug)]
pub struct FenceState {
    next: AtomicU64,
    decode: AtomicU64,
    gpu: AtomicU64,
    released: AtomicU64,
    gpu_active: AtomicBool,
}

impl Default for FenceState {
    fn default() -> Self {
        Self::new()
    }
}

impl FenceState {
    pub fn new() -> Self {
        Self {
            next: AtomicU64::new(0),
            decode: AtomicU64::new(0),
            gpu: AtomicU64::new(0),
            released: AtomicU64::new(0),
            gpu_active: AtomicBool::new(false),
        }
    }

    pub fn next_value(&self) -> u64 {
        self.next.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn publish_decode(&self, value: u64) {
        self.next.fetch_max(value, Ordering::SeqCst);
        self.decode.store(value, Ordering::SeqCst);
    }

    /// Record an externally signalled decoder fence value (e.g. from
    /// `nova-hwdecode::FrameExportMetadata::fence_value`) while preserving
    /// strict monotonic timeline ordering for the next GPU signal.
    pub fn record_external_decode(&self, value: u64) -> Result<u64, BridgeError> {
        if value == 0 {
            return Err(BridgeError::InvalidInput(
                "external decode fence value must be non-zero",
            ));
        }
        if self.gpu_active.load(Ordering::SeqCst) {
            return Err(BridgeError::FrameInFlight);
        }
        self.next.fetch_max(value, Ordering::SeqCst);
        self.decode.store(value, Ordering::SeqCst);
        // Any prior GPU value strictly below `value` has already been waited on
        // by the producer before advancing the timeline to `value`.
        let last_gpu = self.gpu.load(Ordering::SeqCst);
        if last_gpu > 0 && last_gpu < value {
            self.released.fetch_max(last_gpu, Ordering::SeqCst);
        }
        Ok(value)
    }

    pub fn publish_gpu(&self, value: u64) {
        self.gpu.store(value, Ordering::SeqCst);
    }

    pub fn last_decode(&self) -> Option<u64> {
        match self.decode.load(Ordering::SeqCst) {
            0 => None,
            value => Some(value),
        }
    }

    pub fn last_gpu(&self) -> Option<u64> {
        match self.gpu.load(Ordering::SeqCst) {
            0 => None,
            value => Some(value),
        }
    }

    pub fn last_released(&self) -> Option<u64> {
        match self.released.load(Ordering::SeqCst) {
            0 => None,
            value => Some(value),
        }
    }

    /// True while a GPU frame currently holds the aliased planes.
    pub fn is_gpu_active(&self) -> bool {
        self.gpu_active.load(Ordering::SeqCst)
    }

    /// The decoder may copy only after it has waited for the last GPU signal
    /// and no frame is currently sampling the surface.
    pub fn decoder_may_write(&self) -> bool {
        !self.gpu_active.load(Ordering::SeqCst)
            && self.gpu.load(Ordering::SeqCst) <= self.released.load(Ordering::SeqCst)
    }

    /// Check that the decoder is allowed to signal a completed write, and
    /// reserve the next monotonic fence value.
    pub fn try_reserve_decode_signal(&self) -> Result<u64, BridgeError> {
        if !self.decoder_may_write() {
            return Err(BridgeError::OutOfOrder(
                "decoder write before waiting for the previous GPU release",
            ));
        }
        Ok(self.next_value())
    }

    /// Check that a GPU release exists for the decoder to wait on.
    pub fn try_gpu_wait_target(&self) -> Result<u64, BridgeError> {
        self.last_gpu().ok_or(BridgeError::OutOfOrder(
            "no GPU release has been signalled by the importer",
        ))
    }

    /// Atomically acquire the GPU frame slot and return the decode fence value
    /// the GPU must wait on.
    pub fn try_acquire_gpu_frame(&self) -> Result<u64, BridgeError> {
        if self
            .gpu_active
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(BridgeError::FrameInFlight);
        }
        match self.last_decode() {
            Some(decode) => Ok(decode),
            None => {
                self.gpu_active.store(false, Ordering::SeqCst);
                Err(BridgeError::OutOfOrder(
                    "decoder has not signalled a completed copy",
                ))
            }
        }
    }

    #[allow(dead_code)]
    pub(crate) fn begin_gpu_frame(&self) {
        self.gpu_active.store(true, Ordering::SeqCst);
    }

    pub fn end_gpu_frame(&self) {
        self.gpu_active.store(false, Ordering::SeqCst);
    }

    pub fn mark_released(&self, value: u64) {
        self.released.store(value, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_gpu_frame_before_decode_signal() {
        let state = FenceState::new();
        assert!(matches!(
            state.try_acquire_gpu_frame(),
            Err(BridgeError::OutOfOrder(_))
        ));
        assert!(!state.is_gpu_active());
    }

    #[test]
    fn enforces_strict_decode_gpu_release_cycle() {
        let state = FenceState::new();
        assert!(state.decoder_may_write());
        assert!(matches!(
            state.try_gpu_wait_target(),
            Err(BridgeError::OutOfOrder(_))
        ));

        // Frame 1 decode
        let d1 = state.try_reserve_decode_signal().unwrap();
        assert_eq!(d1, 1);
        state.publish_decode(d1);

        // GPU acquires frame 1; overlapping frame or decoder write is blocked.
        let wait_val = state.try_acquire_gpu_frame().unwrap();
        assert_eq!(wait_val, 1);
        assert!(matches!(
            state.try_acquire_gpu_frame(),
            Err(BridgeError::FrameInFlight)
        ));
        assert!(matches!(
            state.try_reserve_decode_signal(),
            Err(BridgeError::OutOfOrder(_))
        ));

        // GPU releases frame 1
        let g1 = state.next_value();
        assert_eq!(g1, 2);
        state.publish_gpu(g1);
        state.end_gpu_frame();

        // Decoder still cannot write until it waits on g1.
        assert!(!state.decoder_may_write());
        assert!(matches!(
            state.try_reserve_decode_signal(),
            Err(BridgeError::OutOfOrder(_))
        ));

        let wait_gpu = state.try_gpu_wait_target().unwrap();
        assert_eq!(wait_gpu, g1);
        state.mark_released(wait_gpu);
        assert_eq!(state.last_released(), Some(g1));
        assert!(state.decoder_may_write());

        // Frame 2 decode advances monotonically.
        let d2 = state.try_reserve_decode_signal().unwrap();
        assert_eq!(d2, 3);
        state.publish_decode(d2);
    }

    #[test]
    fn aborted_gpu_frame_releases_active_lock() {
        let state = FenceState::new();
        let d1 = state.try_reserve_decode_signal().unwrap();
        state.publish_decode(d1);

        let _ = state.try_acquire_gpu_frame().unwrap();
        assert!(state.is_gpu_active());
        // Simulate dropping VideoFrame without submitting.
        state.end_gpu_frame();
        assert!(!state.is_gpu_active());
        assert!(state.decoder_may_write());
        assert_eq!(state.try_acquire_gpu_frame().unwrap(), d1);
    }
}

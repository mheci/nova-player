use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// Real-time-safe volume/mute holder. No mutex on the audio path.
#[derive(Clone)]
pub struct Volume {
    gain: std::sync::Arc<AtomicU32>, // f32 bits
    mute: std::sync::Arc<AtomicBool>,
}

impl Volume {
    pub fn new() -> Self {
        Self {
            gain: std::sync::Arc::new(AtomicU32::new(1.0f32.to_bits())),
            mute: std::sync::Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn set_gain(&self, g: f32) {
        let clamped = g.clamp(0.0, 1.0);
        self.gain.store(clamped.to_bits(), Ordering::Relaxed);
    }

    pub fn gain(&self) -> f32 {
        f32::from_bits(self.gain.load(Ordering::Relaxed))
    }

    pub fn set_mute(&self, m: bool) {
        self.mute.store(m, Ordering::Relaxed);
    }

    pub fn is_mute(&self) -> bool {
        self.mute.load(Ordering::Relaxed)
    }

    /// Effective gain considering mute.
    pub fn effective(&self) -> f32 {
        if self.is_mute() {
            0.0
        } else {
            self.gain()
        }
    }

    pub(crate) fn gain_atomic(&self) -> std::sync::Arc<AtomicU32> {
        self.gain.clone()
    }

    pub(crate) fn mute_atomic(&self) -> std::sync::Arc<AtomicBool> {
        self.mute.clone()
    }
}

impl Default for Volume {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_gain() {
        let v = Volume::new();
        v.set_gain(2.0);
        assert_eq!(v.gain(), 1.0);
        v.set_gain(-1.0);
        assert_eq!(v.gain(), 0.0);
    }

    #[test]
    fn mute_zeroes() {
        let v = Volume::new();
        v.set_gain(0.5);
        v.set_mute(true);
        assert_eq!(v.effective(), 0.0);
        v.set_mute(false);
        assert_eq!(v.effective(), 0.5);
    }
}

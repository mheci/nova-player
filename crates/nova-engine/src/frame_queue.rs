//! Bounded frame queue: metadata plus byte accounting, no pixel data.

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameMeta {
    pub pts: f64,
    pub byte_len: usize,
    pub generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushOutcome {
    Accepted,
    RejectedFull,
    RejectedOversize,
}

#[derive(Debug)]
pub struct FrameQueue {
    max_frames: usize,
    max_bytes: usize,
    frames: Vec<FrameMeta>,
    bytes: usize,
    generation: u64,
}

impl FrameQueue {
    pub fn new(max_frames: usize, max_bytes: usize) -> Self {
        Self {
            max_frames,
            max_bytes,
            frames: Vec::new(),
            bytes: 0,
            generation: 0,
        }
    }

    pub fn max_frames(&self) -> usize {
        self.max_frames
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn is_full(&self) -> bool {
        self.frames.len() >= self.max_frames || self.bytes >= self.max_bytes
    }

    pub fn push(&mut self, mut frame: FrameMeta) -> PushOutcome {
        if frame.byte_len > self.max_bytes {
            return PushOutcome::RejectedOversize;
        }
        let new_bytes = match self.bytes.checked_add(frame.byte_len) {
            Some(v) => v,
            None => return PushOutcome::RejectedFull,
        };
        if self.frames.len() >= self.max_frames
            || self.bytes >= self.max_bytes
            || new_bytes > self.max_bytes
        {
            return PushOutcome::RejectedFull;
        }
        frame.generation = self.generation;
        self.bytes = new_bytes;
        self.frames.push(frame);
        PushOutcome::Accepted
    }

    /// Drop frames older than `threshold_pts`.
    pub fn drop_stale(&mut self, threshold_pts: f64) -> usize {
        let mut removed = 0usize;
        let mut i = 0;
        while i < self.frames.len() {
            if self.frames[i].pts < threshold_pts {
                self.bytes = self.bytes.saturating_sub(self.frames[i].byte_len);
                self.frames.remove(i);
                removed += 1;
            } else {
                i += 1;
            }
        }
        removed
    }

    /// Remove all frames and byte accounting. Does not change generation.
    pub fn clear(&mut self) {
        self.frames.clear();
        self.bytes = 0;
    }

    /// Advance the generation, dropping all frames from the previous generation.
    pub fn advance_generation(&mut self) {
        self.generation = self.generation.saturating_add(1);
        self.clear();
    }

    /// Select the newest frame whose PTS is <= `due_pts` and whose generation
    /// matches the current generation. Removes it and older same-generation frames.
    /// Future frames are retained.
    pub fn select_due(&mut self, due_pts: f64) -> Option<FrameMeta> {
        // Drop stale generations first.
        let mut i = 0;
        while i < self.frames.len() {
            if self.frames[i].generation != self.generation {
                self.bytes = self.bytes.saturating_sub(self.frames[i].byte_len);
                self.frames.remove(i);
            } else {
                i += 1;
            }
        }
        let mut best: Option<usize> = None;
        for (idx, f) in self.frames.iter().enumerate() {
            if f.pts <= due_pts {
                match best {
                    Some(b) if self.frames[b].pts < f.pts => best = Some(idx),
                    None => best = Some(idx),
                    _ => {}
                }
            }
        }
        let idx = best?;
        let selected = self.frames.remove(idx);
        self.bytes = self.bytes.saturating_sub(selected.byte_len);
        let mut i = 0;
        while i < self.frames.len() {
            if self.frames[i].pts < selected.pts {
                self.bytes = self.bytes.saturating_sub(self.frames[i].byte_len);
                self.frames.remove(i);
            } else {
                i += 1;
            }
        }
        Some(selected)
    }

    pub fn frames(&self) -> &[FrameMeta] {
        &self.frames
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_respects_count_bound() {
        let mut q = FrameQueue::new(2, 1024);
        assert_eq!(
            q.push(FrameMeta {
                pts: 0.0,
                byte_len: 10,
                generation: 0,
            }),
            PushOutcome::Accepted
        );
        assert_eq!(
            q.push(FrameMeta {
                pts: 0.1,
                byte_len: 10,
                generation: 0,
            }),
            PushOutcome::Accepted
        );
        assert_eq!(
            q.push(FrameMeta {
                pts: 0.2,
                byte_len: 10,
                generation: 0,
            }),
            PushOutcome::RejectedFull
        );
        assert_eq!(q.len(), 2);
    }

    #[test]
    fn push_respects_byte_bound() {
        let mut q = FrameQueue::new(10, 20);
        assert_eq!(
            q.push(FrameMeta {
                pts: 0.0,
                byte_len: 15,
                generation: 0,
            }),
            PushOutcome::Accepted
        );
        assert_eq!(
            q.push(FrameMeta {
                pts: 0.1,
                byte_len: 10,
                generation: 0,
            }),
            PushOutcome::RejectedFull
        );
        assert_eq!(q.bytes(), 15);
    }

    #[test]
    fn oversize_rejected() {
        let mut q = FrameQueue::new(10, 20);
        assert_eq!(
            q.push(FrameMeta {
                pts: 0.0,
                byte_len: 30,
                generation: 0,
            }),
            PushOutcome::RejectedOversize
        );
        assert!(q.is_empty());
        assert_eq!(q.bytes(), 0);
    }

    #[test]
    fn stale_drop() {
        let mut q = FrameQueue::new(10, 1024);
        q.push(FrameMeta {
            pts: 0.0,
            byte_len: 10,
            generation: 0,
        });
        q.push(FrameMeta {
            pts: 0.5,
            byte_len: 10,
            generation: 0,
        });
        let removed = q.drop_stale(0.3);
        assert_eq!(removed, 1);
        assert_eq!(q.len(), 1);
        assert_eq!(q.bytes(), 10);
    }

    #[test]
    fn select_due_newest() {
        let mut q = FrameQueue::new(10, 1024);
        q.push(FrameMeta {
            pts: 0.0,
            byte_len: 10,
            generation: 0,
        });
        q.push(FrameMeta {
            pts: 0.1,
            byte_len: 10,
            generation: 0,
        });
        q.push(FrameMeta {
            pts: 0.2,
            byte_len: 10,
            generation: 0,
        });
        let f = q.select_due(0.15).unwrap();
        assert!((f.pts - 0.1).abs() < 1e-9);
        assert_eq!(q.len(), 1);
        assert!((q.frames()[0].pts - 0.2).abs() < 1e-9);
    }

    #[test]
    fn future_frames_held() {
        let mut q = FrameQueue::new(10, 1024);
        q.push(FrameMeta {
            pts: 1.0,
            byte_len: 10,
            generation: 0,
        });
        assert!(q.select_due(0.5).is_none());
        assert_eq!(q.len(), 1);
    }

    #[test]
    fn backpressure_signal() {
        let mut q = FrameQueue::new(1, 1024);
        q.push(FrameMeta {
            pts: 0.0,
            byte_len: 10,
            generation: 0,
        });
        assert!(q.is_full());
    }

    #[test]
    fn select_due_none_when_empty() {
        let mut q = FrameQueue::new(4, 1024);
        assert!(q.select_due(1.0).is_none());
    }

    #[test]
    fn old_generation_not_selectable_after_seek() {
        let mut q = FrameQueue::new(10, 1024);
        q.push(FrameMeta {
            pts: 0.0,
            byte_len: 10,
            generation: 99,
        });
        q.advance_generation();
        q.push(FrameMeta {
            pts: 1.0,
            byte_len: 10,
            generation: 0,
        });
        // old gen frame dropped by select_due
        let f = q.select_due(2.0).unwrap();
        assert!((f.pts - 1.0).abs() < 1e-9);
        assert_eq!(q.len(), 0);
    }

    #[test]
    fn clear_empties_queue() {
        let mut q = FrameQueue::new(10, 1024);
        q.push(FrameMeta {
            pts: 0.0,
            byte_len: 10,
            generation: 0,
        });
        q.clear();
        assert!(q.is_empty());
        assert_eq!(q.bytes(), 0);
    }

    #[test]
    fn overflow_rejected_without_mutation() {
        let mut q = FrameQueue::new(10, usize::MAX);
        q.bytes = usize::MAX - 1;
        // simulate by pushing impossible? Instead test checked_add path via direct? We'll push large.
        let out = q.push(FrameMeta {
            pts: 0.0,
            byte_len: 10,
            generation: 0,
        });
        assert_eq!(out, PushOutcome::RejectedFull);
        assert_eq!(q.bytes(), usize::MAX - 1);
    }

    #[test]
    fn zero_bounds_reject() {
        let mut q = FrameQueue::new(0, 0);
        assert!(q.is_full());
        assert_eq!(
            q.push(FrameMeta {
                pts: 0.0,
                byte_len: 0,
                generation: 0,
            }),
            PushOutcome::RejectedFull
        );
    }

    #[test]
    fn exact_byte_fit() {
        let mut q = FrameQueue::new(10, 20);
        assert_eq!(
            q.push(FrameMeta {
                pts: 0.0,
                byte_len: 20,
                generation: 0,
            }),
            PushOutcome::Accepted
        );
        assert_eq!(q.bytes(), 20);
        assert!(q.is_full());
    }
}

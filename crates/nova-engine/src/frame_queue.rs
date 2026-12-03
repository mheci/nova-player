//! Bounded frame queue: metadata plus byte accounting, no pixel data.

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameMeta {
    pub pts: f64,
    pub byte_len: usize,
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
}

impl FrameQueue {
    pub fn new(max_frames: usize, max_bytes: usize) -> Self {
        Self {
            max_frames,
            max_bytes,
            frames: Vec::new(),
            bytes: 0,
        }
    }

    pub fn max_frames(&self) -> usize {
        self.max_frames
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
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

    pub fn push(&mut self, frame: FrameMeta) -> PushOutcome {
        if frame.byte_len > self.max_bytes {
            return PushOutcome::RejectedOversize;
        }
        if self.frames.len() >= self.max_frames || self.bytes + frame.byte_len > self.max_bytes {
            return PushOutcome::RejectedFull;
        }
        self.bytes += frame.byte_len;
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

    /// Select the newest frame whose PTS is <= `due_pts`. Removes it and any
    /// older frames. Future frames are retained.
    pub fn select_due(&mut self, due_pts: f64) -> Option<FrameMeta> {
        // find newest due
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
        // drop older frames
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
                byte_len: 10
            }),
            PushOutcome::Accepted
        );
        assert_eq!(
            q.push(FrameMeta {
                pts: 0.1,
                byte_len: 10
            }),
            PushOutcome::Accepted
        );
        assert_eq!(
            q.push(FrameMeta {
                pts: 0.2,
                byte_len: 10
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
                byte_len: 15
            }),
            PushOutcome::Accepted
        );
        assert_eq!(
            q.push(FrameMeta {
                pts: 0.1,
                byte_len: 10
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
                byte_len: 30
            }),
            PushOutcome::RejectedOversize
        );
        assert!(q.is_empty());
    }

    #[test]
    fn stale_drop() {
        let mut q = FrameQueue::new(10, 1024);
        q.push(FrameMeta {
            pts: 0.0,
            byte_len: 10,
        });
        q.push(FrameMeta {
            pts: 0.5,
            byte_len: 10,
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
        });
        q.push(FrameMeta {
            pts: 0.1,
            byte_len: 10,
        });
        q.push(FrameMeta {
            pts: 0.2,
            byte_len: 10,
        });
        let f = q.select_due(0.15).unwrap();
        assert!((f.pts - 0.1).abs() < 1e-9);
        // older dropped, future retained
        assert_eq!(q.len(), 1);
        assert!((q.frames()[0].pts - 0.2).abs() < 1e-9);
    }

    #[test]
    fn future_frames_held() {
        let mut q = FrameQueue::new(10, 1024);
        q.push(FrameMeta {
            pts: 1.0,
            byte_len: 10,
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
        });
        assert!(q.is_full());
    }

    #[test]
    fn select_due_none_when_empty() {
        let mut q = FrameQueue::new(4, 1024);
        assert!(q.select_due(1.0).is_none());
    }
}

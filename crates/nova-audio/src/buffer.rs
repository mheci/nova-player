use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// Bounded single-producer/single-consumer ring buffer of interleaved f32 samples.
///
/// True SPSC ownership: only the producer writes `write`, only the consumer
/// writes `read`. The producer snapshots `read` with Acquire and the consumer
/// snapshots `write` with Acquire; sample slots are published by the producer's
/// Release on `write` and retired by the consumer's Release on `read`.
///
/// Overflow policy is **drop-newest**: when the ring is full, only the frames
/// that fit are written; the rest of that push is dropped and counted in
/// `overruns`. There is no drop-oldest path, because that would require the
/// producer to write `read`, which would race the consumer. Capacity is chosen
/// from the 300 ms `BufferPolicy`, so overflow is a rare backpressure event,
/// never the way the stream is paced.
pub struct RingBuffer {
    buf: Vec<AtomicU32>,
    capacity: usize,
    channels: usize,
    write: AtomicUsize,
    read: AtomicUsize,
    overruns: AtomicU64,
    underruns: AtomicU64,
    callbacks: AtomicU64,
    requested_samples: AtomicU64,
    written_samples: AtomicU64,
    pushed_samples: AtomicU64,
    push_calls: AtomicU64,
    min_available: AtomicU64,
}

impl RingBuffer {
    pub fn new(capacity_samples: usize) -> Self {
        Self::with_channels(capacity_samples, 1)
    }

    pub fn with_channels(capacity_samples: usize, channels: usize) -> Self {
        let ch = channels.max(1);
        let cap = capacity_samples.max(ch);
        // round capacity down to whole frames
        let cap = (cap / ch) * ch;
        let cap = cap.max(ch);
        let mut buf = Vec::with_capacity(cap);
        for _ in 0..cap {
            buf.push(AtomicU32::new(0));
        }
        Self {
            buf,
            capacity: cap,
            channels: ch,
            write: AtomicUsize::new(0),
            read: AtomicUsize::new(0),
            overruns: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
            callbacks: AtomicU64::new(0),
            requested_samples: AtomicU64::new(0),
            written_samples: AtomicU64::new(0),
            pushed_samples: AtomicU64::new(0),
            push_calls: AtomicU64::new(0),
            min_available: AtomicU64::new(cap as u64),
        }
    }

    /// Drop all queued samples and reset counters. Call only while the
    /// consumer is paused: a live cpal callback could otherwise pop a slot
    /// between the `write` and `read` stores.
    pub fn clear(&self) {
        self.write.store(0, Ordering::Release);
        self.read.store(0, Ordering::Release);
        self.overruns.store(0, Ordering::Relaxed);
        self.underruns.store(0, Ordering::Relaxed);
        self.callbacks.store(0, Ordering::Relaxed);
        self.requested_samples.store(0, Ordering::Relaxed);
        self.written_samples.store(0, Ordering::Relaxed);
        self.pushed_samples.store(0, Ordering::Relaxed);
        self.push_calls.store(0, Ordering::Relaxed);
        self.min_available
            .store(self.capacity as u64, Ordering::Relaxed);
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Push interleaved samples, returning the number of samples actually
    /// written. Frame alignment is enforced: a length that is not a multiple of
    /// `channels` is rejected (returns 0) so L/R can never be swapped.
    ///
    /// Overflow is drop-newest: at most the free space is written, the tail is
    /// discarded and counted in `overruns`. `read` is never written here.
    pub fn push(&self, data: &[f32]) -> usize {
        if self.channels > 1 && !data.len().is_multiple_of(self.channels) {
            return 0;
        }
        if data.is_empty() {
            return 0;
        }
        let w = self.write.load(Ordering::Relaxed);
        let r = self.read.load(Ordering::Acquire);
        let used = w.wrapping_sub(r).min(self.capacity);
        let free = self.capacity - used;
        let mut n = free.min(data.len());
        n = (n / self.channels) * self.channels;
        for (i, slot) in data[..n].iter().enumerate() {
            self.buf[(w + i) % self.capacity].store(slot.to_bits(), Ordering::Relaxed);
        }
        self.write.store(w.wrapping_add(n), Ordering::Release);
        self.pushed_samples.fetch_add(n as u64, Ordering::Relaxed);
        self.push_calls.fetch_add(1, Ordering::Relaxed);
        let dropped = data.len() - n;
        if dropped > 0 {
            self.overruns.fetch_add(dropped as u64, Ordering::Relaxed);
        }
        n
    }

    /// Pop into `out`. Non-frame-aligned requests are rejected (zeros written,
    /// 0 returned) so a partial frame can never shift the L/R alignment of the
    /// next callback. This `read` store is the only one in the ring.
    pub fn pop_into(&self, out: &mut [f32]) -> usize {
        if self.channels > 1 && !out.len().is_multiple_of(self.channels) {
            out.fill(0.0);
            self.callbacks.fetch_add(1, Ordering::Relaxed);
            self.requested_samples
                .fetch_add(out.len() as u64, Ordering::Relaxed);
            self.underruns
                .fetch_add(out.len() as u64, Ordering::Relaxed);
            return 0;
        }
        let r = self.read.load(Ordering::Relaxed);
        let w = self.write.load(Ordering::Acquire);
        let avail = w.wrapping_sub(r).min(self.capacity);
        let to_read = out.len().min(avail);
        for (i, slot) in out[..to_read].iter_mut().enumerate() {
            *slot = f32::from_bits(self.buf[(r + i) % self.capacity].load(Ordering::Relaxed));
        }
        for slot in out.iter_mut().skip(to_read) {
            *slot = 0.0;
        }
        self.callbacks.fetch_add(1, Ordering::Relaxed);
        self.requested_samples
            .fetch_add(out.len() as u64, Ordering::Relaxed);
        self.written_samples
            .fetch_add(to_read as u64, Ordering::Relaxed);
        self.min_available
            .fetch_min(avail as u64, Ordering::Relaxed);
        self.read.store(r.wrapping_add(to_read), Ordering::Release);
        if to_read < out.len() {
            self.underruns
                .fetch_add((out.len() - to_read) as u64, Ordering::Relaxed);
        }
        to_read
    }

    pub fn overruns(&self) -> u64 {
        self.overruns.load(Ordering::Relaxed)
    }

    pub fn underruns(&self) -> u64 {
        self.underruns.load(Ordering::Relaxed)
    }

    pub fn available(&self) -> usize {
        let w = self.write.load(Ordering::Acquire);
        let r = self.read.load(Ordering::Acquire);
        w.wrapping_sub(r).min(self.capacity)
    }

    pub fn callbacks(&self) -> u64 {
        self.callbacks.load(Ordering::Relaxed)
    }

    pub fn requested_samples(&self) -> u64 {
        self.requested_samples.load(Ordering::Relaxed)
    }

    pub fn written_samples(&self) -> u64 {
        self.written_samples.load(Ordering::Relaxed)
    }

    pub fn pushed_samples(&self) -> u64 {
        self.pushed_samples.load(Ordering::Relaxed)
    }

    pub fn push_calls(&self) -> u64 {
        self.push_calls.load(Ordering::Relaxed)
    }

    pub fn min_available(&self) -> u64 {
        self.min_available.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn bounded_no_growth() {
        let rb = RingBuffer::new(4);
        assert_eq!(rb.push(&[1.0, 2.0, 3.0, 4.0, 5.0]), 4);
        assert_eq!(rb.overruns(), 1);
        assert_eq!(rb.available(), 4);
        let mut out = [0.0; 4];
        rb.pop_into(&mut out);
        assert_eq!(out, [1.0, 2.0, 3.0, 4.0]);
    }

    #[test]
    fn underrun_counts() {
        let rb = RingBuffer::new(8);
        let mut out = [0.0; 4];
        let n = rb.pop_into(&mut out);
        assert_eq!(n, 0);
        assert_eq!(rb.underruns(), 4);
        assert_eq!(out, [0.0; 4]);
    }

    #[test]
    fn wraparound() {
        let rb = RingBuffer::new(4);
        rb.push(&[1.0, 2.0]);
        let mut o = [0.0; 2];
        rb.pop_into(&mut o);
        rb.push(&[3.0, 4.0, 5.0, 6.0]);
        let mut o2 = [0.0; 4];
        rb.pop_into(&mut o2);
        assert_eq!(o2, [3.0, 4.0, 5.0, 6.0]);
    }

    #[test]
    fn delayed_prefill_zero_underruns() {
        // The device callback is already live while the producer takes 200 ms
        // to reach prefill. The consumer waits for a full prefill before it
        // starts reading, mirroring AudioOutput::start() being guarded.
        const PREFILL: usize = 11_520; // 120 ms, stereo @ 48 kHz
        let rb = Arc::new(RingBuffer::with_channels(28_800, 2)); // 300 ms
        let ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let rb_c = rb.clone();
        let ready_c = ready.clone();
        let consumer = thread::spawn(move || {
            while !ready_c.load(std::sync::atomic::Ordering::Acquire) {
                thread::sleep(std::time::Duration::from_millis(1));
            }
            let mut out = vec![0.0f32; 4096];
            while rb_c.available() >= out.len() {
                rb_c.pop_into(&mut out);
            }
        });
        thread::sleep(std::time::Duration::from_millis(200));
        while rb.available() < PREFILL {
            let buf = vec![0.1f32; 8192];
            rb.push(&buf);
        }
        ready.store(true, std::sync::atomic::Ordering::Release);
        consumer.join().unwrap();
        assert_eq!(rb.underruns(), 0);
    }

    #[test]
    fn overflow_drop_newest_no_stale() {
        let rb = RingBuffer::with_channels(8, 2); // 4 frames
        rb.push(&[1.0, 1.0, 2.0, 2.0, 3.0, 3.0, 4.0, 4.0]);
        // burst larger than capacity: the ring is already full, so the whole
        // new burst is dropped and counted once (drop-newest).
        let written = rb.push(&[5.0, 5.0, 6.0, 6.0, 7.0, 7.0, 8.0, 8.0, 9.0, 9.0]);
        assert_eq!(written, 0);
        assert_eq!(rb.overruns(), 10); // 10 dropped samples = 5 frames
        let mut out = vec![0.0f32; 8];
        rb.pop_into(&mut out);
        assert_eq!(out, vec![1.0, 1.0, 2.0, 2.0, 3.0, 3.0, 4.0, 4.0]);
    }

    #[test]
    fn frame_alignment_rejected() {
        let rb = RingBuffer::with_channels(8, 2);
        assert_eq!(rb.push(&[1.0, 2.0, 3.0]), 0);
        assert_eq!(rb.push(&[1.0, 2.0]), 2);
        let mut out = [0.0f32; 3];
        assert_eq!(rb.pop_into(&mut out), 0);
        assert_eq!(out, [0.0; 3]);
        let mut aligned = [0.0f32; 2];
        assert_eq!(rb.pop_into(&mut aligned), 2);
        assert_eq!(aligned, [1.0, 2.0]); // L/R still in order
    }

    #[test]
    fn simulated_realtime_zero_errors() {
        // Deterministic fake sink: producer and consumer run at the same rate.
        let cap = 960;
        let rb = RingBuffer::new(cap);
        let chunk = 96usize;
        while rb.available() < cap / 2 {
            let buf = vec![0.25f32; chunk];
            rb.push(&buf);
        }
        for _ in 0..100 {
            rb.push(&vec![0.25f32; chunk]);
            let mut out = vec![0.0f32; chunk];
            rb.pop_into(&mut out);
        }
        assert_eq!(rb.overruns(), 0);
        assert_eq!(rb.underruns(), 0);
    }

    /// Concurrent producer/consumer check: each frame encodes its index in L
    /// and its negation in R. Any replay, reorder or L/R swap is detected.
    /// Returns (frames read, mismatches, replays, overruns, underruns).
    fn concurrent_ring(capacity: usize, total_frames: usize) -> (u64, u64, u64, u64, u64) {
        use std::sync::atomic::AtomicBool;
        let ring = Arc::new(RingBuffer::with_channels(capacity, 2));
        let done = Arc::new(AtomicBool::new(false));
        let prod_ring = ring.clone();
        let prod_done = done.clone();
        let producer = thread::spawn(move || {
            let mut frame = 0usize;
            while frame < total_frames {
                let chunk = [512usize, 8192][(frame / 512) % 2].min(total_frames - frame);
                let mut buf = Vec::with_capacity(chunk * 2);
                for i in 0..chunk {
                    let v = (frame + i) as f32;
                    buf.push(v);
                    buf.push(-v);
                }
                prod_ring.push(&buf);
                frame += chunk;
            }
            prod_done.store(true, Ordering::Release);
        });
        let cons_ring = ring.clone();
        let cons_done = done.clone();
        let consumer = thread::spawn(move || {
            let mut out = vec![0.0f32; 2 * 4096];
            let mut expected = 0u64;
            let mut mismatch = 0u64;
            let mut replay = 0u64;
            let mut frames = 0u64;
            loop {
                let n = cons_ring.pop_into(&mut out);
                for pair in out[..n].as_chunks::<2>().0 {
                    let l = pair[0];
                    let r = pair[1];
                    let idx = l as u64;
                    if l != -r || idx as f32 != l {
                        mismatch += 1;
                    } else if idx < expected {
                        replay += 1;
                    } else {
                        expected = idx + 1;
                    }
                    frames += 1;
                }
                if cons_done.load(Ordering::Acquire) && cons_ring.available() == 0 {
                    break;
                }
                if n == 0 {
                    thread::yield_now();
                }
            }
            (frames, mismatch, replay)
        });
        producer.join().unwrap();
        let (frames, mismatch, replay) = consumer.join().unwrap();
        assert_eq!(mismatch, 0, "L/R mismatch or corrupted sample");
        assert_eq!(replay, 0, "replay/reorder of frames");
        (frames, mismatch, replay, ring.overruns(), ring.underruns())
    }

    #[test]
    fn concurrent_one_million_samples_no_overflow() {
        // 500k stereo frames = 1M samples, capacity much larger than the run.
        let (frames, _, _, overruns, _) = concurrent_ring(2_000_000, 500_000);
        assert_eq!(frames, 500_000, "no frames should be dropped");
        assert_eq!(overruns, 0, "no overflow expected with a large ring");
    }

    #[test]
    fn concurrent_one_million_samples_with_overflow() {
        // Same stream through a small ring: drop-newest must stay ordered.
        let (frames, _, _, overruns, _) = concurrent_ring(16_384, 500_000);
        assert!(overruns > 0, "small ring must drop the newest frames");
        assert!(frames > 0 && frames <= 500_000);
    }
}

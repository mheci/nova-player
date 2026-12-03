use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// Bounded single-producer/single-consumer ring buffer of interleaved f32 samples.
pub struct RingBuffer {
    buf: Vec<AtomicU32>,
    capacity: usize,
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
        let cap = capacity_samples.max(1);
        let mut buf = Vec::with_capacity(cap);
        for _ in 0..cap {
            buf.push(AtomicU32::new(0));
        }
        Self {
            buf,
            capacity: cap,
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

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn push(&self, data: &[f32]) -> usize {
        let w = self.write.load(Ordering::Acquire);
        let r = self.read.load(Ordering::Acquire);
        let used = w.wrapping_sub(r);
        let free = self.capacity.saturating_sub(used);
        let to_write = data.len().min(free);
        for i in 0..to_write {
            self.buf[(w + i) % self.capacity].store(data[i].to_bits(), Ordering::Relaxed);
        }
        self.write
            .store(w.wrapping_add(to_write), Ordering::Release);
        self.pushed_samples
            .fetch_add(to_write as u64, Ordering::Relaxed);
        self.push_calls.fetch_add(1, Ordering::Relaxed);
        if to_write < data.len() {
            self.overruns
                .fetch_add((data.len() - to_write) as u64, Ordering::Relaxed);
        }
        to_write
    }

    pub fn pop_into(&self, out: &mut [f32]) -> usize {
        let r = self.read.load(Ordering::Acquire);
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
    fn simulated_realtime_zero_errors() {
        // Deterministic fake sink: producer and consumer run at the same rate.
        let cap = 960;
        let rb = RingBuffer::new(cap);
        let chunk = 96usize;
        // Prefill half.
        while rb.available() < cap / 2 {
            let buf = vec![0.25f32; chunk];
            rb.push(&buf);
        }
        // Run 3 seconds worth at 48k? Use chunk steps.
        let steps = 100usize;
        for _ in 0..steps {
            // producer emits one chunk
            let buf = vec![0.25f32; chunk];
            rb.push(&buf);
            // consumer consumes one chunk
            let mut out = vec![0.0f32; chunk];
            rb.pop_into(&mut out);
        }
        assert_eq!(rb.overruns(), 0);
        assert_eq!(rb.underruns(), 0);
    }
}

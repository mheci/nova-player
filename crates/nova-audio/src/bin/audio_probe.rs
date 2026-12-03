use nova_audio::{AudioOutput, BufferPolicy, Feeder};
use std::time::Duration;

fn main() {
    let duration_secs: u64 = std::env::var("NOVA_DURATION_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(3);
    let duration = Duration::from_secs(duration_secs);
    let out = match AudioOutput::open() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("audio open failed: {e}");
            if std::env::var("NOVA_MUTE").as_deref() == Ok("1") {
                AudioOutput::open_headless()
            } else {
                return;
            }
        }
    };

    println!(
        "device: {}  sample_rate: {}  channels: {}  headless: {}",
        out.device_name(),
        out.sample_rate(),
        out.channels(),
        out.is_headless()
    );

    if out.is_headless() {
        println!("headless: no device sink; no feed and no counters apply");
        std::thread::sleep(duration);
        return;
    }

    let delay_ms: u64 = std::env::var("NOVA_PREFILL_DELAY_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if delay_ms > 0 {
        std::thread::sleep(Duration::from_millis(delay_ms));
    }

    let mut phase = 0.0f32;
    let src_rate = 44100u32;
    let policy = BufferPolicy::default();
    let mut feeder = match Feeder::new(out, src_rate, 2, 4096, policy) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("feeder: {e}");
            return;
        }
    };

    let report = match feeder.run(duration, move || {
        let chunk_frames = 4096usize;
        let mut input = vec![0.0f32; chunk_frames * 2];
        for i in 0..chunk_frames {
            let t = (phase + i as f32) / src_rate as f32;
            let v = (t * 440.0 * 2.0 * std::f32::consts::PI).sin() * 0.2;
            input[i * 2] = v;
            input[i * 2 + 1] = v;
        }
        phase += chunk_frames as f32;
        input
    }) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("feed: {e}");
            return;
        }
    };

    let out = feeder.output;
    let ring = out.ring();
    println!(
        "underruns: {}  overruns: {}  resyncs: {}  callbacks: {}  requested: {}  written: {}  pushed: {}  push_calls: {}  min_avail: {}  capacity: {}",
        out.underruns(),
        out.overruns(),
        report.resyncs,
        ring.callbacks(),
        ring.requested_samples(),
        ring.written_samples(),
        ring.pushed_samples(),
        ring.push_calls(),
        ring.min_available(),
        ring.capacity()
    );
}

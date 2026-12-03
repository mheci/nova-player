use nova_audio::{AudioOutput, Resampler};
use std::thread;
use std::time::{Duration, Instant};

fn main() {
    let duration = Duration::from_secs(3);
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

    let sr = out.sample_rate();
    let ch = out.channels() as usize;
    let ring = out.ring();

    if out.is_headless() {
        // No device sink: do not feed, so no overrun measurement applies.
        thread::sleep(duration);
    } else {
        let src_rate = 44100u32;
        let mut resampler = match Resampler::new(src_rate, sr, 2, 1024) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("resampler: {e}");
                return;
            }
        };

        let handle = thread::spawn(move || {
            let mut phase: f32 = 0.0;
            let chunk_frames = 4096usize;
            let chunk_dur = Duration::from_secs_f64(chunk_frames as f64 / src_rate as f64);

            let gen_chunk = |phase: &mut f32, resampler: &mut Resampler, ch: usize| -> Vec<f32> {
                let mut input = vec![0.0f32; chunk_frames * 2];
                for i in 0..chunk_frames {
                    let t = (*phase + i as f32) / src_rate as f32;
                    let v = (t * 440.0 * 2.0 * std::f32::consts::PI).sin() * 0.2;
                    input[i * 2] = v;
                    input[i * 2 + 1] = v;
                }
                *phase += chunk_frames as f32;
                let resampled = match resampler.push(&input) {
                    Ok(v) => v,
                    Err(e) => {
                        eprintln!("resample err: {e}");
                        return Vec::new();
                    }
                };
                if ch == 2 {
                    resampled
                } else {
                    let frames = resampled.len() / 2;
                    let mut b = vec![0.0f32; frames * ch];
                    for f in 0..frames {
                        let l = resampled[f * 2];
                        let r = resampled[f * 2 + 1];
                        b[f * ch] = l;
                        if ch > 1 {
                            b[f * ch + 1] = r;
                        }
                    }
                    b
                }
            };

            // Prefill to ~half capacity before real-time pacing.
            let target = (ring.capacity() / 2).max(chunk_frames * 2);
            while ring.available() < target {
                let buf = gen_chunk(&mut phase, &mut resampler, ch);
                if buf.is_empty() {
                    break;
                }
                ring.push(&buf);
            }

            let start = Instant::now();
            let mut next = Instant::now();
            while start.elapsed() < duration {
                let buf = gen_chunk(&mut phase, &mut resampler, ch);
                if buf.is_empty() {
                    break;
                }
                ring.push(&buf);
                next += chunk_dur;
                let now = Instant::now();
                if next > now {
                    thread::sleep(next - now);
                }
            }
        });

        handle.join().unwrap();
        // let device drain
        thread::sleep(Duration::from_millis(200));
    }

    let ring = out.ring();
    println!(
        "underruns: {}  overruns: {}  callbacks: {}  requested: {}  written: {}  pushed: {}  push_calls: {}  min_avail: {}  capacity: {}",
        out.underruns(),
        out.overruns(),
        ring.callbacks(),
        ring.requested_samples(),
        ring.written_samples(),
        ring.pushed_samples(),
        ring.push_calls(),
        ring.min_available(),
        ring.capacity()
    );
}

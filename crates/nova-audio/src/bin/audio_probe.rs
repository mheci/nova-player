use nova_audio::{AudioOutput, Resampler};
use std::thread;
use std::time::{Duration, Instant};

fn main() {
    let duration = Duration::from_secs(3);
    let out = match AudioOutput::open() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("audio open failed: {e}");
            // headless fallback for NOVA_MUTE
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

    // Producer thread: 440 Hz sine at 44100, resampled to device rate.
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
        let start = Instant::now();
        while start.elapsed() < duration {
            let mut input = vec![0.0f32; chunk_frames * 2];
            for i in 0..chunk_frames {
                let t = (phase + i as f32) / src_rate as f32;
                let v = (t * 440.0 * 2.0 * std::f32::consts::PI).sin() * 0.2;
                input[i * 2] = v;
                input[i * 2 + 1] = v;
            }
            phase += chunk_frames as f32;

            let resampled = match resampler.push(&input) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("resample err: {e}");
                    break;
                }
            };

            // expand to device channel count
            let buf = if ch == 2 {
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
            };

            ring.push(&buf);
            thread::sleep(Duration::from_secs_f64(
                chunk_frames as f64 / src_rate as f64,
            ));
        }
    });

    handle.join().unwrap();
    // let device drain
    thread::sleep(Duration::from_millis(200));

    println!(
        "underruns: {}  overruns: {}",
        out.underruns(),
        out.overruns()
    );
}

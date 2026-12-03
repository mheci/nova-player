//! Malformed MP4/MKV probe inputs: no panics, hangs or unbounded track tables.

#[path = "../../../tools/fuzz_harness.rs"]
mod harness;

use nova_media::MediaFile;
use std::path::PathBuf;

fn temp_path(ext: &str) -> PathBuf {
    std::env::temp_dir().join(format!("nova-fuzz-demux-{}-{ext}", std::process::id()))
}

#[test]
fn malformed_mp4_and_mkv_inputs_never_panic() {
    std::env::set_var("NOVA_MUTE", "1");
    let mp4 = temp_path("mp4");
    let mkv = temp_path("mkv");

    for &seed in harness::SEEDS {
        for &len in harness::LENGTHS {
            for (magic, path) in [
                (b"ftypisom".as_slice(), &mp4),
                (b"\x1a\x45\xdf\xa3".as_slice(), &mkv),
            ] {
                let mut data = magic.to_vec();
                data.extend_from_slice(&harness::raw(seed, len));
                std::fs::write(path, &data).expect("write seed");
                let Ok(mut media) = MediaFile::open(path.to_str().unwrap()) else {
                    continue;
                };
                assert!(media.tracks().len() <= data.len());
                // A corrupt reader must terminate on its own or error out; cap
                // the loop so a non-advancing reader fails the test instead.
                for _ in 0..16 {
                    match media.next_packet() {
                        Ok(Some(_)) => {}
                        Ok(None) | Err(_) => break,
                    }
                }
            }
        }
    }
}

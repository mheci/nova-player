//! Malformed MP4/MKV probe inputs: no panics, hangs or unbounded track tables.

#[path = "../../../tools/fuzz_harness.rs"]
mod harness;

use nova_media::MediaFile;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

struct ExclusiveTempDir(PathBuf);

impl ExclusiveTempDir {
    fn new() -> Self {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        for attempt in 0u64..1024 {
            let candidate = base.join(format!("nova-fuzz-demux-{pid}-{nanos}-{attempt}"));
            // `create_dir` fails atomically if any file, directory, or symlink exists.
            if fs::create_dir(&candidate).is_ok() {
                return Self(candidate);
            }
        }
        panic!("failed to create exclusive temporary directory for malformed_demux");
    }

    fn write_new_case(&self, index: usize, ext: &str, bytes: &[u8]) -> PathBuf {
        let path = self.0.join(format!("case-{index}.{ext}"));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .expect("create_new fuzz input without following symlinks");
        file.write_all(bytes).expect("write fuzz seed");
        path
    }
}

impl Drop for ExclusiveTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Validly framed 20-byte ISO-BMFF `ftyp` box so MP4 mutations reach box/moov parsing.
const MP4_FTYP_BOX: &[u8] = b"\x00\x00\x00\x14ftypisom\x00\x00\x02\x00isom";
/// Valid `ftyp` followed by an opening `moov`/`mvhd` header prefix.
const MP4_FTYP_MOOV_PREFIX: &[u8] =
    b"\x00\x00\x00\x14ftypisom\x00\x00\x02\x00isom\x00\x00\x00\x18moov\x00\x00\x00\x10mvhd";
/// EBML header magic for Matroska/WebM.
const MKV_EBML_MAGIC: &[u8] = b"\x1a\x45\xdf\xa3";

#[test]
fn malformed_mp4_and_mkv_inputs_never_panic() {
    std::env::set_var("NOVA_MUTE", "1");
    assert!(harness::seeds_cover_all_patterns());
    let temp_dir = ExclusiveTempDir::new();
    let mut case_index = 0usize;

    for &seed in harness::SEEDS {
        for &len in harness::LENGTHS {
            for (prefix, ext) in [
                (MP4_FTYP_BOX, "mp4"),
                (MP4_FTYP_MOOV_PREFIX, "mp4"),
                (MKV_EBML_MAGIC, "mkv"),
            ] {
                let mut data = prefix.to_vec();
                data.extend_from_slice(&harness::raw(seed, len));
                case_index += 1;
                let path = temp_dir.write_new_case(case_index, ext, &data);

                let open_result = MediaFile::open(path.to_str().expect("utf-8 temp path"));
                if let Ok(mut media) = open_result {
                    assert!(media.tracks().len() <= data.len());
                    // A corrupt reader must terminate with EOF (`Ok(None)`) or an error (`Err`)
                    // within a bounded number of packet reads; fail if it loops indefinitely.
                    let max_packets = data.len().saturating_add(16);
                    let mut terminated = false;
                    for _ in 0..max_packets {
                        match media.next_packet() {
                            Ok(Some(_)) => {}
                            Ok(None) | Err(_) => {
                                terminated = true;
                                break;
                            }
                        }
                    }
                    drop(media);
                    let _ = fs::remove_file(&path);
                    assert!(
                        terminated,
                        "corrupt {ext} reader did not terminate within {max_packets} reads (seed={seed}, len={len})"
                    );
                } else {
                    let _ = fs::remove_file(&path);
                }
            }
        }
    }
}

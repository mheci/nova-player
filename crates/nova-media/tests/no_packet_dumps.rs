use std::fs;
use std::path::{Path, PathBuf};

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

#[test]
fn no_source_writes_packet_bytes_or_logs_payloads() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    sources(&root, &mut files);
    assert!(!files.is_empty());
    for file in files {
        let source = fs::read_to_string(&file).unwrap();
        for forbidden in [
            "failpkt",
            "fs::write",
            "write_all",
            "pkt.data.iter",
            "packet.data.iter",
            "first=[",
        ] {
            assert!(
                !source.contains(forbidden),
                "{} contains forbidden packet-dump pattern {forbidden:?}",
                file.display()
            );
        }
    }
}

#[test]
fn probe_logs_index_size_and_codec_only() {
    let source = include_str!("../src/bin/media_probe.rs");
    assert!(source.contains("index={packet_index}"));
    assert!(source.contains("size={}"));
    assert!(source.contains("codec={codec}"));
    assert!(source.contains("file_name()"));
    assert!(!source.contains("println!(\"file: {}\", path)"));
}

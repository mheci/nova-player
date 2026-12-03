#![forbid(unsafe_code)]
//! Manual headless probe: decode a local file, play it, render one frame.

use nova_e2e::{run_probe, REFRESH_HZ};
use std::path::Path;
use std::time::Instant;

fn usage() -> &'static str {
    "usage: e2e_probe <file> [seconds]\n\nDefaults: seconds = 3\nSet NOVA_MUTE=1; playback uses the explicit headless path either way."
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let path = match args.next() {
        Some(path) if path != "--help" && path != "-h" => path,
        _ => {
            eprintln!("{}", usage());
            std::process::exit(2);
        }
    };
    let seconds = match args.next() {
        Some(value) => value.parse::<f64>()?,
        None => 3.0,
    };
    let name = Path::new(&path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("<file>");

    let started = Instant::now();
    let report = run_probe(&path, seconds)?;
    let wall = started.elapsed().as_secs_f64();
    println!("file: {name}");
    println!(
        "headless: true  refresh: {REFRESH_HZ:.0} Hz  wall: {wall:.3}s  eof: {}",
        report.eof
    );
    println!(
        "media_time: {:.3}s  video_frames: {}  audio_blocks: {}  audio_frames: {}",
        report.media_time, report.video_frames, report.audio_blocks, report.audio_frames
    );
    println!(
        "selected_frames: {}  rendered: {}x{}  rgba_len: {}",
        report.selected_frames, report.width, report.height, report.rgba_len
    );
    println!("errors: {}", report.errors);

    if report.errors > 0 || report.selected_frames == 0 || report.rgba_len == 0 {
        std::process::exit(1);
    }
    Ok(())
}

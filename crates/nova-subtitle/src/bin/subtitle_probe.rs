#![forbid(unsafe_code)]
//! Renders the SRT and ASS fixtures at 1080p/4K, snapshots the GPU glyph atlas,
//! and prints active cues.

use nova_subtitle::{parse_auto, Bitmap, RenderOptions, Renderer, Rgba};
use std::path::{Path, PathBuf};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let out_dir = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("target/subtitle-probe"));
    std::fs::create_dir_all(&out_dir)?;

    let srt = parse_auto(include_str!("../../fixtures/basic.srt"))?;
    let ass = parse_auto(include_str!("../../fixtures/advanced.ass"))?;

    println!(
        "SRT: {} events, {} styles",
        srt.events().len(),
        srt.styles().len()
    );
    print_cues(&srt, &[0.0, 0.5, 2.2, 4.5, 7.5, 10.0]);

    println!();
    println!(
        "ASS: {} events, {} styles",
        ass.events().len(),
        ass.styles().len()
    );
    print_cues(&ass, &[0.0, 0.6, 2.2, 3.0, 4.8, 7.5, 10.0]);

    let options = RenderOptions {
        background: Some(Rgba::rgb(18, 20, 28)),
    };
    let mut renderer = Renderer::new();
    let renders = [
        ("srt-1.5s.png", &srt, 1.5, "SRT @ 1.5s"),
        ("ass-2.2s.png", &ass, 2.2, "ASS overlap @ 2.2s"),
        ("ass-4.8s.png", &ass, 4.8, "ASS tags @ 4.8s"),
    ];

    println!();
    for (file, track, time, label) in renders {
        let bitmap = renderer
            .render_track_at(track, time, 1920, 1080, &options)
            .ok_or_else(|| std::io::Error::other("subtitle bitmap size overflow"))?;
        report_png(&out_dir, file, label, &bitmap)?;
    }

    let four_k = renderer
        .render_track_at(&srt, 1.5, 3840, 2160, &options)
        .ok_or_else(|| std::io::Error::other("subtitle bitmap size overflow"))?;
    report_png(&out_dir, "srt-1.5s-4k.png", "SRT @ 4K", &four_k)?;

    let frame = renderer
        .atlas_track_at(&ass, 2.2, 1920, 1080)
        .ok_or_else(|| std::io::Error::other("subtitle atlas allocation failed"))?;
    println!(
        "Atlas: {} commands ({} glyphs, {} decorations), generation {}",
        frame.commands.len(),
        frame.glyphs.len(),
        frame.decorations.len(),
        renderer.atlas().generation()
    );
    let size = renderer.atlas().size();
    let atlas = Bitmap::from_rgba(size, size, renderer.atlas().rgba().to_vec())
        .ok_or_else(|| std::io::Error::other("atlas snapshot size mismatch"))?;
    report_png(&out_dir, "glyph-atlas.png", "GPU glyph atlas", &atlas)?;

    // Raw coverage lives in alpha; a grey RGB copy is easier to inspect.
    let preview: Vec<u8> = atlas
        .rgba()
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|pixel| [pixel[3], pixel[3], pixel[3], 255])
        .collect();
    let preview = Bitmap::from_rgba(size, size, preview)
        .ok_or_else(|| std::io::Error::other("atlas preview size mismatch"))?;
    report_png(
        &out_dir,
        "glyph-atlas-preview.png",
        "GPU atlas coverage",
        &preview,
    )?;
    Ok(())
}

fn report_png(
    out_dir: &Path,
    file: &str,
    label: &str,
    bitmap: &Bitmap,
) -> Result<(), Box<dyn std::error::Error>> {
    let path = out_dir.join(file);
    bitmap.write_png(&path)?;
    let absolute: &Path = &std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
    println!(
        "{label}: {} ({}x{}, {} bytes)",
        absolute.display(),
        bitmap.width,
        bitmap.height,
        std::fs::metadata(&path)?.len()
    );
    Ok(())
}

fn print_cues(track: &nova_subtitle::Track, times: &[f64]) {
    for time in times {
        let active = track.active_at(*time);
        if active.is_empty() {
            println!("  t={time:>5.2}s: (none)");
        } else {
            println!("  t={time:>5.2}s: {} active", active.len());
            for event in active {
                let text = event.text.replace('\n', " / ");
                println!(
                    "    [{:.3}..{:.3}] layer {} style {} | {}",
                    event.start, event.end, event.layer, event.style, text
                );
            }
        }
    }
}

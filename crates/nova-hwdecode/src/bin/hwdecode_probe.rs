//! Headless D3D11VA probe for Nova.
//!
//! Opens a real file through `nova-media`, converts its access units to Annex B
//! with the container-declared format, decodes on the GPU, and reports frame,
//! timing and luma-readback data. No window, swapchain or display mode.

#[cfg(not(windows))]
fn main() {
    eprintln!("nova-hwdecode: D3D11VA is Windows-only in this spike");
}

#[cfg(windows)]
fn main() {
    if let Err(error) = run() {
        eprintln!("nova-hwdecode: {error}");
        std::process::exit(1);
    }
}

#[cfg(windows)]
fn run() -> Result<(), Box<dyn std::error::Error>> {
    use std::fs::File;
    use std::io::{BufWriter, Write};
    use std::time::Instant;

    use nova_hwdecode::{Codec, HwDecoder};
    use nova_media::bitstream::{
        contains_start_code, to_annexb_with_format, BitstreamFormat, NalLengthSize, NalSyntax,
    };
    use nova_media::{MediaFile, Packet, TrackKind, VideoCodec, VideoDecoder};

    let mut path = None;
    let mut max_frames = None;
    let mut dump_luma = None;
    let mut per_frame_hashes = false;
    let mut software = false;
    let mut probe_only = false;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--file" | "-f" => {
                i += 1;
                path = args.get(i).cloned();
            }
            "--max" | "-n" => {
                i += 1;
                max_frames = args.get(i).and_then(|v| v.parse::<usize>().ok());
            }
            "--dump-luma" => {
                i += 1;
                dump_luma = args.get(i).cloned();
            }
            "--hashes" => per_frame_hashes = true,
            "--software" => software = true,
            "--probe" => probe_only = true,
            "--help" | "-h" => {
                println!(
                    "usage: hwdecode_probe --file <path> [--max N] [--dump-luma out.yuv] [--hashes] [--software] [--probe]"
                );
                return Ok(());
            }
            other => return Err(format!("unknown argument {other}").into()),
        }
        i += 1;
    }
    let path = path.ok_or("missing --file <path>")?;

    let media = MediaFile::open(&path)?;
    let mut media = media;
    let track = media
        .tracks()
        .iter()
        .find(|track| matches!(track.kind, TrackKind::Video))
        .ok_or("file has no video track")?
        .clone();
    let codec = match track.codec.as_str() {
        "h264" => Codec::H264,
        "hevc" => Codec::Hevc,
        other => return Err(format!("unsupported video codec {other}").into()),
    };
    let width = track.width.unwrap_or(1920) as u32;
    let height = track.height.unwrap_or(1080) as u32;
    println!("file: {path}");
    println!(
        "track: codec={} {}x{} extra={} bytes",
        track.codec,
        width,
        height,
        track.extra_data.as_ref().map_or(0, Vec::len)
    );

    let info = HwDecoder::probe(codec, width, height)?;
    println!("adapter: {}", info.adapter);
    println!(
        "d3d11va: profile={} guid={} nv12={} configs={} raw={} min_rt={} decoder={}",
        info.profile,
        info.profile_guid,
        info.nv12_supported,
        info.config_count,
        info.config_bitstream_raw,
        info.config_min_render_targets,
        info.decoder_created
    );
    println!(
        "texture: {}x{} shared_nt_handle={} bind_flags=0x{:x} misc_flags=0x{:x}",
        info.texture_width,
        info.texture_height,
        info.shared_handle,
        info.texture_bind_flags,
        info.texture_misc_flags
    );
    if probe_only {
        return Ok(());
    }

    let format = track.bitstream_format.unwrap_or_else(|| {
        if track.extra_data.as_deref().is_some_and(contains_start_code) {
            BitstreamFormat::AnnexB
        } else {
            BitstreamFormat::LengthPrefixed(NalLengthSize::Four)
        }
    });
    let syntax = match codec {
        Codec::H264 => NalSyntax::H264,
        Codec::Hevc => NalSyntax::H265,
    };
    println!("bitstream: {format:?}");

    let mut packets: Vec<Packet> = Vec::new();
    let mut access_units: Vec<Vec<u8>> = Vec::new();
    while let Some(packet) = media.next_packet()? {
        if packet.track_id != track.id {
            continue;
        }
        let annexb = to_annexb_with_format(&packet.data, format, syntax)?;
        packets.push(packet);
        access_units.push(annexb);
        if max_frames.is_some_and(|max| access_units.len() >= max) {
            break;
        }
    }
    println!("access_units: {}", access_units.len());

    let mut decoder = HwDecoder::new(codec, width, height, track.extra_data.as_deref())?;
    let mut dump = match dump_luma {
        Some(path) => Some(BufWriter::new(File::create(path)?)),
        None => None,
    };

    let mut frames = 0usize;
    let mut errors = 0usize;
    let mut last_frame = None;
    let mut first_luma = None;
    let mut cpu_ms = 0.0f64;
    decoder.begin_gpu_timing()?;
    for (index, (packet, annexb)) in packets.iter().zip(&access_units).enumerate() {
        let decode_started = Instant::now();
        let decoded = decoder.decode_access_unit(annexb, packet.pts);
        cpu_ms += decode_started.elapsed().as_secs_f64() * 1000.0;
        match decoded {
            Ok(Some(frame)) => {
                frames += 1;
                if first_luma.is_none() {
                    first_luma = Some(decoder.read_luma(&frame)?);
                }
                if per_frame_hashes || dump.is_some() {
                    let luma = decoder.read_luma(&frame)?;
                    if per_frame_hashes {
                        println!(
                            "frame {index}: pts={} slot={} min={} max={} mean={:.2} hash={:016x}",
                            frame.pts, frame.slot, luma.min, luma.max, luma.mean, luma.hash
                        );
                    }
                    if let Some(writer) = dump.as_mut() {
                        writer.write_all(&luma.data)?;
                    }
                }
                last_frame = Some(frame);
            }
            Ok(None) => {}
            Err(error) => {
                errors += 1;
                eprintln!("frame {index}: {error}");
                if errors >= 4 {
                    break;
                }
            }
        }
    }
    let gpu_ms = decoder.end_gpu_timing()?;
    if let Some(writer) = dump.as_mut() {
        writer.flush()?;
    }
    if let Some(frame) = last_frame {
        let _ = decoder.read_luma(&frame);
    }

    println!(
        "hardware: frames={frames} errors={errors} cpu_ms={cpu_ms:.2} gpu_ms={} fps={:.2}",
        gpu_ms.map_or("n/a".to_string(), |ms| format!("{ms:.2}")),
        frames as f64 / (cpu_ms / 1000.0).max(1e-9)
    );
    if let Some(luma) = &first_luma {
        println!(
            "first_luma: {}x{} min={} max={} mean={:.2} hash={:016x}",
            luma.width, luma.height, luma.min, luma.max, luma.mean, luma.hash
        );
    }
    println!(
        "handles: texture=0x{:x} resource=0x{:x} shared={}",
        decoder.texture_ptr().unwrap_or(0),
        decoder.resource_ptr().unwrap_or(0),
        decoder
            .shared_handle()
            .map_or("none".to_string(), |handle| format!("0x{handle:x}"))
    );

    if software {
        let media_codec = match codec {
            Codec::H264 => VideoCodec::H264,
            Codec::Hevc => VideoCodec::H265,
        };
        let mut soft = VideoDecoder::with_format(media_codec, track.extra_data.as_deref(), format)?;
        let started = Instant::now();
        let mut soft_frames = 0usize;
        let mut soft_errors = 0usize;
        for packet in &packets {
            match soft.decode_video(packet) {
                Ok(decoded) => soft_frames += decoded.len(),
                Err(error) => {
                    soft_errors += 1;
                    eprintln!("software: {error}");
                    if soft_errors >= 4 {
                        break;
                    }
                }
            }
        }
        soft_frames += soft.flush_video().len();
        let software_ms = started.elapsed().as_secs_f64() * 1000.0;
        println!(
            "software: frames={soft_frames} errors={soft_errors} cpu_ms={software_ms:.2} fps={:.2}",
            soft_frames as f64 / (software_ms / 1000.0).max(1e-9)
        );
    }
    Ok(())
}

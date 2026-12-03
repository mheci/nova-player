use nova_media::{AudioDecoder, MediaFile, TrackKind, VideoCodec, VideoDecoder};
use std::time::Instant;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!("usage: media_probe <file> [--seconds N | --frames N]");
        std::process::exit(2);
    }
    let mut path: Option<String> = None;
    let mut seconds_limit: Option<f64> = None;
    let mut frames_limit: Option<usize> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--seconds" => {
                i += 1;
                seconds_limit = Some(args[i].parse().expect("bad seconds"));
            }
            "--frames" => {
                i += 1;
                frames_limit = Some(args[i].parse().expect("bad frames"));
            }
            _ => {
                if path.is_none() {
                    path = Some(args[i].clone());
                }
            }
        }
        i += 1;
    }
    let path = path.expect("missing file");
    let start = Instant::now();
    let mut media = MediaFile::open(&path).expect("open failed");

    println!("file: {}", path);
    for t in media.tracks() {
        let hex: String = t
            .extra_data
            .as_ref()
            .map(|d| {
                d.iter()
                    .take(16)
                    .map(|b| format!("{:02x}", b))
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_default();
        println!(
            "track {} {:?} codec={} {}x{} sr={:?} ch={:?} tb={:?} extra=[{}]",
            t.id,
            t.kind,
            t.codec,
            t.width.unwrap_or(0),
            t.height.unwrap_or(0),
            t.sample_rate,
            t.channels,
            t.time_base,
            hex
        );
    }

    let mut video_decoders: std::collections::HashMap<u32, VideoDecoder> =
        std::collections::HashMap::new();
    let mut audio_decoders: std::collections::HashMap<u32, AudioDecoder> =
        std::collections::HashMap::new();
    for t in media.tracks() {
        match t.kind {
            TrackKind::Video => {
                let vc = if t.codec == "h264" {
                    VideoCodec::H264
                } else if t.codec == "hevc" {
                    VideoCodec::H265
                } else {
                    continue;
                };
                match VideoDecoder::new(vc, t.extra_data.as_deref()) {
                    Ok(d) => {
                        video_decoders.insert(t.id, d);
                    }
                    Err(e) => eprintln!("video decoder init failed: {e}"),
                }
            }
            TrackKind::Audio if t.codec == "aac" => {
                match AudioDecoder::new(t.extra_data.as_deref()) {
                    Ok(d) => {
                        audio_decoders.insert(t.id, d);
                    }
                    Err(e) => eprintln!("audio decoder init failed: {e}"),
                }
            }
            _ => {}
        }
    }

    let mut video_packets = 0usize;
    let mut video_frames = 0usize;
    let mut audio_packets = 0usize;
    let mut audio_frames = 0usize;
    let mut errors = 0usize;
    let mut frames_decoded_limit_hit = false;

    loop {
        let pkt = match media.next_packet() {
            Ok(Some(p)) => p,
            Ok(None) => break,
            Err(e) => {
                eprintln!("demux error: {e}");
                errors += 1;
                break;
            }
        };

        if let Some(limit) = seconds_limit {
            let tb = media
                .tracks()
                .iter()
                .find(|t| t.id == pkt.track_id)
                .and_then(|t| t.time_base);
            if let Some((n, d)) = tb {
                let secs = pkt.pts as f64 * (n as f64) / (d as f64);
                if secs >= limit {
                    frames_decoded_limit_hit = true;
                    break;
                }
            }
        }

        if video_decoders.contains_key(&pkt.track_id) {
            video_packets += 1;
            let dec = video_decoders.get_mut(&pkt.track_id).unwrap();
            match dec.decode_packet(&pkt) {
                Ok(n) => video_frames += n,
                Err(e) => {
                    if errors == 0 {
                        std::fs::write(
                            "C:/Users/ash/AppData/Local/Temp/opencode/failpkt.bin",
                            &pkt.data,
                        )
                        .ok();
                    }
                    errors += 1;
                    if errors <= 20 {
                        let hex: String = pkt
                            .data
                            .iter()
                            .take(16)
                            .map(|b| format!("{:02x}", b))
                            .collect::<Vec<_>>()
                            .join(" ");
                        eprintln!(
                            "video decode error #{}: {} pkt_num={} pkt_len={} first=[{}]",
                            errors,
                            e,
                            video_packets,
                            pkt.data.len(),
                            hex
                        );
                    }
                }
            }
            if let Some(limit) = frames_limit {
                if video_frames >= limit {
                    frames_decoded_limit_hit = true;
                    break;
                }
            }
        } else if audio_decoders.contains_key(&pkt.track_id) {
            audio_packets += 1;
            let dec = audio_decoders.get_mut(&pkt.track_id).unwrap();
            match dec.decode_packet(&pkt) {
                Ok(n) => audio_frames += n,
                Err(e) => {
                    errors += 1;
                    if errors <= 20 {
                        eprintln!("audio decode error: {e}");
                    }
                }
            }
        }
    }

    for dec in video_decoders.values_mut() {
        video_frames += dec.flush();
    }

    let elapsed = start.elapsed();
    let fps = if elapsed.as_secs_f64() > 0.0 {
        video_frames as f64 / elapsed.as_secs_f64()
    } else {
        0.0
    };
    println!("video_packets: {}", video_packets);
    println!("video_frames: {}", video_frames);
    println!("audio_packets: {}", audio_packets);
    println!("audio_frames: {}", audio_frames);
    println!("errors: {}", errors);
    println!("elapsed_sec: {:.3}", elapsed.as_secs_f64());
    println!("fps: {:.2}", fps);
    if frames_decoded_limit_hit {
        println!("stopped_by_limit: true");
    }
    if errors > 0 {
        std::process::exit(1);
    }
}

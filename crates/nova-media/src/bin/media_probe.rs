use nova_media::{
    AudioDecoder, BitstreamFormat, MediaError, MediaFile, Packet, Track, TrackKind, VideoCodec,
    VideoDecoder,
};
use std::collections::HashMap;
use std::path::Path;
use std::time::Instant;

/// A demuxer that keeps returning the same bad packet is not recoverable.
const MAX_CONSECUTIVE_DEMUX_ERRORS: usize = 64;
const MAX_REPORTED_ERRORS: usize = 20;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!("usage: media_probe <file> [--seconds N | --frames N | --seek N]");
        std::process::exit(2);
    }
    let mut path: Option<String> = None;
    let mut seconds_limit: Option<f64> = None;
    let mut frames_limit: Option<usize> = None;
    let mut seek_seconds: Option<f64> = None;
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
            "--seek" => {
                i += 1;
                seek_seconds = Some(args[i].parse().expect("bad seek seconds"));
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

    // Never log a full path.
    println!(
        "file: {}",
        Path::new(&path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("<file>")
    );
    for t in media.tracks() {
        println!(
            "track {} {:?} codec={} {}x{} sr={:?} ch={:?} tb={:?} format={:?}",
            t.id,
            t.kind,
            t.codec,
            t.width.unwrap_or(0),
            t.height.unwrap_or(0),
            t.sample_rate,
            t.channels,
            t.time_base,
            t.bitstream_format
        );
    }

    let mut video_decoders: HashMap<u32, VideoDecoder> = HashMap::new();
    let mut audio_decoders: HashMap<u32, AudioDecoder> = HashMap::new();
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
                // The format comes from the container/codec configuration, not
                // from sniffing packet bytes.
                let format = t.bitstream_format.unwrap_or(BitstreamFormat::AnnexB);
                match VideoDecoder::with_format(vc, t.extra_data.as_deref(), format) {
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

    let codecs: HashMap<u32, String> = media
        .tracks()
        .iter()
        .map(|t| (t.id, t.codec.clone()))
        .collect();

    let mut seek_actual: Option<f64> = None;
    let mut pre_seek_packets = 0usize;
    let mut pre_seek_frames = 0usize;
    if let Some(target) = seek_seconds {
        let outcome = media.seek(target).expect("seek failed");
        for dec in video_decoders.values_mut() {
            dec.reset().expect("video decoder reset failed");
        }
        for dec in audio_decoders.values_mut() {
            dec.reset().expect("audio decoder reset failed");
        }
        println!("seek_target_sec: {:.3}", outcome.target_seconds);
        println!("seek_actual_sec: {:.3}", outcome.actual_seconds);
        println!("seek_track_id: {}", outcome.track_id);
        println!("seek_packets_discarded: {}", outcome.packets_discarded);
        println!("seek_packets_after_seek: {}", outcome.packets_after_seek);
        seek_actual = Some(outcome.actual_seconds);
    }

    let mut video_packets = 0usize;
    let mut video_frames = 0usize;
    let mut audio_packets = 0usize;
    let mut audio_frames = 0usize;
    let mut demux_errors = 0usize;
    let mut decode_errors = 0usize;
    let mut consecutive_demux_errors = 0usize;
    let mut packet_index = 0usize;
    let mut frames_decoded_limit_hit = false;
    let mut aborted = false;

    loop {
        let pkt = match media.next_packet() {
            Ok(Some(p)) => p,
            Ok(None) => break,
            Err(MediaError::ContainerFatal(e)) => {
                eprintln!("fatal demux error at packet_index={packet_index}: {e}");
                aborted = true;
                break;
            }
            Err(e) => {
                demux_errors += 1;
                consecutive_demux_errors += 1;
                if demux_errors <= MAX_REPORTED_ERRORS {
                    eprintln!(
                        "skip demux error #{demux_errors} at packet_index={packet_index}: {e}"
                    );
                }
                if consecutive_demux_errors >= MAX_CONSECUTIVE_DEMUX_ERRORS {
                    eprintln!("too many consecutive demux errors; aborting");
                    aborted = true;
                    break;
                }
                continue;
            }
        };
        consecutive_demux_errors = 0;
        packet_index += 1;

        let pre_seek = seek_actual.is_some_and(|actual| {
            packet_seconds(&pkt, media.tracks()).is_some_and(|s| s < actual - 1e-4)
        });
        if pre_seek {
            pre_seek_packets += 1;
        }
        let frames_before = video_frames + audio_frames;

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

        if let Some(dec) = video_decoders.get_mut(&pkt.track_id) {
            video_packets += 1;
            let codec = codecs
                .get(&pkt.track_id)
                .map(String::as_str)
                .unwrap_or("video");
            match dec.decode_packet(&pkt) {
                Ok(n) => video_frames += n,
                Err(e) => {
                    decode_errors += 1;
                    if decode_errors <= MAX_REPORTED_ERRORS {
                        // Never log payload bytes or a full path.
                        eprintln!(
                            "skip video decode error #{decode_errors}: index={packet_index} size={} codec={codec}: {e}",
                            pkt.data.len()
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
        } else if let Some(dec) = audio_decoders.get_mut(&pkt.track_id) {
            audio_packets += 1;
            match dec.decode_packet(&pkt) {
                Ok(n) => audio_frames += n,
                Err(e) => {
                    decode_errors += 1;
                    if decode_errors <= MAX_REPORTED_ERRORS {
                        eprintln!(
                            "skip audio decode error #{decode_errors}: index={packet_index} size={} codec={}: {e}",
                            pkt.data.len(),
                            codecs.get(&pkt.track_id).map(String::as_str).unwrap_or("audio")
                        );
                    }
                }
            }
        }
        if pre_seek {
            pre_seek_frames += video_frames + audio_frames - frames_before;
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
    if seek_actual.is_some() {
        println!("pre_seek_packets: {}", pre_seek_packets);
        println!("pre_seek_frames: {}", pre_seek_frames);
    }
    println!("demux_errors: {}", demux_errors);
    println!("decode_errors: {}", decode_errors);
    println!("errors: {}", demux_errors + decode_errors);
    println!("elapsed_sec: {:.3}", elapsed.as_secs_f64());
    println!("fps: {:.2}", fps);
    if aborted {
        println!("aborted: true");
    }
    if frames_decoded_limit_hit {
        println!("stopped_by_limit: true");
    }
    if demux_errors + decode_errors > 0 || aborted || pre_seek_packets > 0 || pre_seek_frames > 0 {
        std::process::exit(1);
    }
}

fn packet_seconds(pkt: &Packet, tracks: &[Track]) -> Option<f64> {
    let track = tracks.iter().find(|t| t.id == pkt.track_id)?;
    let (n, d) = track.time_base?;
    Some(pkt.pts as f64 * (n as f64) / (d as f64))
}

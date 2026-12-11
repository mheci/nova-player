//! Integration tests for pure-Rust HTTP range streaming (`RustPlayer::open_url`),
//! growing-file playback (`RustPlayer::open_growing_file`), pure-Rust
//! `probe_media_info`, URL/credential redaction on error, external subtitle
//! discovery, `DisplaySyncConfig`, and `AutoProfileEngine` evaluation.

use nova_app_engine::{
    discover_external_subtitles, evaluate_auto_profiles, media_context_from_info, probe_media_info,
    probe_media_info_source, probe_media_info_url, AudioStreamInfo, AutoProfileEngine,
    BufferedByteSource, ChromaSubsampling, ColorMetadata, ColorPrimaries, Config,
    DisplaySyncConfig, FileSource, GrowingConfig, GrowingFileSource, MatrixCoefficients,
    RustMediaInfo, RustPlayer, TransferCharacteristics, VideoStreamInfo,
};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once};
use std::thread;
use std::time::{Duration, Instant};

fn mute() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| std::env::set_var("NOVA_MUTE", "1"));
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name)
}

/// Minimal loopback HTTP range server for offline streaming tests.
struct RangeServer {
    addr: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl RangeServer {
    fn start(payload: Vec<u8>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("local addr").to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let data = Arc::new(payload);

        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                        let data = Arc::clone(&data);
                        thread::spawn(move || handle_client(stream, &data));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }
}

impl Drop for RangeServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn handle_client(mut stream: std::net::TcpStream, data: &[u8]) {
    let Ok(reader_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(reader_stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }
    let method = request_line.split_whitespace().next().unwrap_or("GET");
    let mut range_header: Option<String> = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.eq_ignore_ascii_case("range") {
                range_header = Some(v.trim().to_owned());
            }
        }
    }

    if method == "HEAD" {
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
            data.len()
        );
        let _ = stream.write_all(resp.as_bytes());
        return;
    }

    if let Some(range) = range_header.and_then(|r| r.strip_prefix("bytes=").map(str::to_owned)) {
        if let Some((s, e)) = range.split_once('-') {
            if let Ok(start) = s.trim().parse::<usize>() {
                let end = e
                    .trim()
                    .parse::<usize>()
                    .unwrap_or_else(|_| data.len().saturating_sub(1))
                    .min(data.len().saturating_sub(1));
                if start < data.len() && start <= end {
                    let slice = &data[start..=end];
                    let header = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        data.len(),
                        slice.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(slice);
                    return;
                }
            }
        }
        let resp = format!(
            "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            data.len()
        );
        let _ = stream.write_all(resp.as_bytes());
        return;
    }

    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        data.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(data);
}

#[test]
fn open_url_streams_loopback_http_and_delivers_bgra_frames() {
    mute();
    let bytes = std::fs::read(fixture("h264_aac_720p_3s.mp4")).expect("read mp4 fixture");
    let server = RangeServer::start(bytes);
    let url = server.url("/stream/video.mp4?token=SECRET_STREAM_TOKEN");

    let player = RustPlayer::open_url(&url, Config::default()).expect("open_url");
    let info = player.media_info().expect("probed media info");
    assert_eq!(info.container_format, "mp4");
    assert!(!info.video_streams.is_empty());

    // Verify display sync passthrough on streamed player.
    player.set_display_sync(DisplaySyncConfig::hz(120));
    assert!(player.display_sync().enabled);

    let deadline = Instant::now() + Duration::from_secs(6);
    let mut frames = 0usize;
    while frames < 3 && Instant::now() < deadline {
        if let Ok(frame) = player.frames().try_recv() {
            assert_eq!(frame.width, 1280);
            assert_eq!(frame.height, 720);
            assert_eq!(frame.bgra.len(), 1280 * 720 * 4);
            player.frames().recycle(frame);
            frames += 1;
        } else {
            thread::sleep(Duration::from_millis(10));
        }
    }
    assert!(
        frames >= 3,
        "expected at least 3 streamed BGRA frames, got {frames}"
    );
    player.shutdown();
}

#[test]
fn open_growing_file_plays_appended_media() {
    mute();
    let bytes = std::fs::read(fixture("h264_aac_720p_3s.mp4")).expect("read mp4 fixture");
    let temp = std::env::temp_dir().join(format!(
        "nova-app-engine-growing-{}.mp4",
        std::process::id()
    ));
    let split = bytes.len() / 2;
    std::fs::write(&temp, &bytes[..split]).expect("write initial growing prefix");

    let growing = Arc::new(
        GrowingFileSource::open(
            &temp,
            GrowingConfig {
                timeout: Duration::from_secs(5),
                ..GrowingConfig::default()
            },
        )
        .expect("open growing source"),
    );
    growing
        .finalize_at(bytes.len() as u64)
        .expect("set known final length");

    // Simulate a live magnet download appending the remaining bytes concurrently.
    let writer_path = temp.clone();
    let tail = bytes[split..].to_vec();
    let writer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(30));
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&writer_path)
            .expect("open for append");
        file.write_all(&tail).expect("append tail");
        file.flush().expect("flush tail");
    });

    let player = RustPlayer::open_growing_source(growing, Some("mp4"), Config::default())
        .expect("open growing source in RustPlayer");

    let deadline = Instant::now() + Duration::from_secs(6);
    let mut got_frame = false;
    while Instant::now() < deadline {
        if let Ok(frame) = player.frames().try_recv() {
            assert!(frame.width > 0 && frame.height > 0);
            player.frames().recycle(frame);
            got_frame = true;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(got_frame, "growing file playback delivered no frames");
    player.shutdown();
    let _ = writer.join();
    let _ = std::fs::remove_file(&temp);
}

#[test]
fn url_and_credential_redaction_on_errors() {
    mute();
    let bad_url = "https://alice:SUPER_SECRET_PASS@127.0.0.1:1/private/movie.mp4?token=LEAK_ME_NOT";
    let open_err = RustPlayer::open_url(bad_url, Config::default())
        .err()
        .expect("invalid URL with credentials must fail")
        .to_string();
    for forbidden in [
        "alice",
        "SUPER_SECRET_PASS",
        "/private/",
        "movie.mp4",
        "LEAK_ME_NOT",
    ] {
        assert!(
            !open_err.contains(forbidden),
            "open_url error leaked {forbidden:?}: {open_err}"
        );
    }

    let probe_err = probe_media_info_url(bad_url)
        .expect_err("probe_media_info_url with credentials must fail")
        .to_string();
    for forbidden in [
        "alice",
        "SUPER_SECRET_PASS",
        "/private/",
        "movie.mp4",
        "LEAK_ME_NOT",
    ] {
        assert!(
            !probe_err.contains(forbidden),
            "probe_media_info_url error leaked {forbidden:?}: {probe_err}"
        );
    }
}

#[test]
fn pure_rust_probe_hdr10_auto_profiles_and_external_subtitle_discovery() {
    mute();
    let path = fixture("h264_aac_720p_3s_chapters.mp4");
    let info = probe_media_info(&path).expect("probe local mp4");
    assert_eq!(info.container_format, "mp4");
    assert!(info.duration_seconds.unwrap_or(0.0) > 2.0);
    assert_eq!(info.video_streams.len(), 1);
    assert_eq!(info.video_streams[0].width, Some(1280));
    assert_eq!(info.video_streams[0].height, Some(720));

    // Probing through BufferedByteSource matches direct file probing.
    let buffered = BufferedByteSource::with_default_config(Arc::new(
        FileSource::open(&path).expect("open file source"),
    ));
    let from_src =
        probe_media_info_source(Box::new(buffered), Some("mp4")).expect("probe byte source");
    assert_eq!(from_src, info);

    // Evaluate AutoProfileEngine with synthetic 4K 10-bit BT.2020 PQ HDR10 + 5.1 RustMediaInfo.
    let hdr_info = RustMediaInfo {
        container_format: "mkv".into(),
        file_size: Some(4_000_000_000),
        duration_seconds: Some(7200.0),
        overall_bitrate_bps: Some(4_444_444),
        chapters: Vec::new(),
        video_streams: vec![VideoStreamInfo {
            track_id: 1,
            codec: "hevc".into(),
            profile: Some("Main 10".into()),
            level: Some("5.1".into()),
            width: Some(3840),
            height: Some(2160),
            fps: Some(23.976),
            bit_depth: Some(10),
            chroma_subsampling: ChromaSubsampling::Yuv420,
            color: ColorMetadata {
                primaries: ColorPrimaries::Bt2020,
                transfer: TransferCharacteristics::Pq,
                matrix: MatrixCoefficients::Bt2020Ncl,
                full_range: false,
            },
            is_hdr: true,
            language: Some("eng".into()),
            title: None,
            is_default: true,
            is_forced: false,
            time_base: Some((1, 1000)),
        }],
        audio_streams: vec![AudioStreamInfo {
            track_id: 2,
            codec: "aac".into(),
            sample_rate: Some(48_000),
            channels: Some(6),
            bits_per_sample: None,
            language: Some("eng".into()),
            title: None,
            is_default: true,
            is_forced: false,
            is_commentary: false,
            is_hearing_impaired: false,
            time_base: Some((1, 48_000)),
        }],
        subtitle_streams: Vec::new(),
    };
    assert!(hdr_info.has_hdr());
    assert!(hdr_info.video_streams[0].color.is_hdr10());

    let ctx = media_context_from_info(&hdr_info, false, false);
    assert!(ctx.is_hdr);
    assert_eq!(ctx.bit_depth, 10);
    assert_eq!(ctx.width, 3840);
    assert_eq!(ctx.audio_channels, 6);

    let engine = AutoProfileEngine::with_builtins();
    let eval = evaluate_auto_profiles(&engine, &hdr_info, false, false);
    assert!(
        eval.matched_profiles.iter().any(|p| p == "hdr-cinema"),
        "expected hdr-cinema profile match, got {:?}",
        eval.matched_profiles
    );
    assert!(
        eval.matched_profiles
            .iter()
            .any(|p| p == "surround-downmix"),
        "expected surround-downmix profile match, got {:?}",
        eval.matched_profiles
    );

    // External subtitle discovery picks up sidecar .srt/.ass files cleanly.
    let dir = std::env::temp_dir().join(format!("nova-sub-disc-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let media_file = dir.join("Episode01.mkv");
    let srt_file = dir.join("Episode01.en.srt");
    let ass_file = dir.join("Episode01.ja.forced.ass");
    std::fs::write(&media_file, b"").expect("write dummy video");
    std::fs::write(&srt_file, b"1\n00:00:01,000 --> 00:00:02,000\nHello\n").expect("write srt");
    std::fs::write(&ass_file, b"[Script Info]\n").expect("write ass");

    let discovered = discover_external_subtitles(&media_file);
    assert_eq!(discovered.len(), 2);
    assert!(discovered
        .iter()
        .any(|s| s.language.as_deref() == Some("en")));
    assert!(discovered
        .iter()
        .any(|s| s.language.as_deref() == Some("ja") && s.is_forced));

    let _ = std::fs::remove_dir_all(&dir);
}

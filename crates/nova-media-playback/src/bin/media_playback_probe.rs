use nova_media_playback::{
    MediaAudioSource, MediaSource, MediaStats, MediaVideoSource, MAX_AUDIO_PENDING_BLOCKS,
    MAX_AUDIO_PENDING_BYTES, MAX_VIDEO_PENDING_BYTES, MAX_VIDEO_PENDING_FRAMES,
};
use nova_playback::{AudioSource, PlaybackCommand, PlaybackCore, PlaybackEvent, VideoQueueLimits};
use std::env;
use std::path::Path;
use std::time::{Duration, Instant};

/// The whole set of `Send` handles moved to the worker by `--worker`.
struct ProbeHandles {
    media: MediaSource,
    audio: MediaAudioSource,
    video: MediaVideoSource,
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        eprintln!(
            "usage: media_playback_probe <file> [--seconds N] [--seek N]... [--slice-ms N] [--device] [--worker]"
        );
        std::process::exit(2);
    }
    let mut path: Option<String> = None;
    let mut seconds = 3.0f64;
    let mut slice_ms = 100u64;
    let mut seeks = Vec::new();
    let mut device = false;
    let mut worker = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--seconds" => {
                i += 1;
                seconds = parse(&args[i], "seconds");
            }
            "--slice-ms" => {
                i += 1;
                slice_ms = parse(&args[i], "slice-ms");
            }
            "--seek" => {
                i += 1;
                seeks.push(parse(&args[i], "seek"));
            }
            "--device" => device = true,
            "--worker" => worker = true,
            other if path.is_none() => path = Some(other.to_owned()),
            other => {
                eprintln!("unknown argument: {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }
    let path = path.expect("missing file");
    let name = Path::new(&path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("<file>")
        .to_owned();

    let Ok(media) = MediaSource::open(&path) else {
        eprintln!("open failed for {name}");
        std::process::exit(1);
    };
    // All three handles are `Send`: create them here, then move the whole set
    // to a single decode worker with `--worker`.
    let handles = ProbeHandles {
        audio: media.audio(),
        video: media.video(),
        media,
    };
    if worker {
        std::thread::spawn(move || run(handles, &name, seconds, seeks, slice_ms, device))
            .join()
            .expect("decode worker panicked");
    } else {
        run(handles, &name, seconds, seeks, slice_ms, device);
    }
}

fn run(
    handles: ProbeHandles,
    name: &str,
    seconds: f64,
    seeks: Vec<f64>,
    slice_ms: u64,
    device: bool,
) {
    let ProbeHandles {
        media,
        audio: source_audio,
        video: source_video,
    } = handles;
    let audio = Box::new(source_audio) as Box<dyn AudioSource>;
    let channels = audio.channels();
    let rate = audio.sample_rate();
    let period = Duration::from_millis(16);
    let limits = VideoQueueLimits::default();
    let mut core = match PlaybackCore::new_with_video_limits(audio, period, limits) {
        Ok(core) => core,
        Err(error) => {
            eprintln!("playback open failed: {error}");
            std::process::exit(1);
        }
    };
    if !device && !core.is_headless() {
        eprintln!("note: set NOVA_MUTE=1 for a headless run");
    }
    println!(
        "file: {}  audio: {} ch (container: {}) @ {} Hz  headless: {}  refresh: 60 Hz  video queue: {:?}",
        name,
        channels,
        media
            .declared_channels()
            .map_or("unknown".into(), |c| c.to_string()),
        rate,
        core.is_headless(),
        limits
    );
    println!(
        "pending caps: audio {} blocks / {} bytes  video {} frames / {} bytes",
        MAX_AUDIO_PENDING_BLOCKS,
        MAX_AUDIO_PENDING_BYTES,
        MAX_VIDEO_PENDING_FRAMES,
        MAX_VIDEO_PENDING_BYTES
    );

    let mut video = source_video;
    let slice = Duration::from_millis(slice_ms.max(1));
    let started = Instant::now();
    let mut run_errors = 0usize;
    let mut selected = 0u64;
    let mut presented = 0u64;
    let mut last_report = None;
    let deadline = started + Duration::from_secs_f64(seconds.max(0.0));

    while Instant::now() < deadline {
        match core.run_for(slice.min(deadline.saturating_duration_since(Instant::now()))) {
            Ok(report) => {
                let eof = report.eof;
                last_report = Some(report);
                if eof {
                    break;
                }
            }
            Err(error) => {
                run_errors += 1;
                eprintln!("run error: {error}");
                break;
            }
        }
        // Decoding stays paced by the audio-master clock: only frames due by
        // now are admitted, under the core's byte/frame caps.
        let max_pts = core.media_time() + 0.05;
        video.push_until(&mut core, max_pts);
        let now = Instant::now();
        while let Some(frame) = core.next_video_frame(now) {
            selected += 1;
            if matches!(
                core.video_present_decision(now, &frame),
                nova_playback::PresentAction::Present
            ) {
                presented += 1;
            }
        }
    }

    let stats = media.stats();
    print_stats(&stats, "playback");
    if let Some(report) = last_report {
        println!(
            "clock: media_time: {:.3}s  played_frames: {}  prefill_frames: {}",
            core.media_time(),
            report.played_frames,
            report.prefill_frames
        );
    }
    let (audio_queued, audio_bytes, video_queued, video_bytes) = media.pending();
    println!(
        "adapter queue: audio {}/{} blocks ({} bytes)  video {}/{} frames ({} bytes)  stalled: {}",
        audio_queued,
        MAX_AUDIO_PENDING_BLOCKS,
        audio_bytes,
        video_queued,
        MAX_VIDEO_PENDING_FRAMES,
        video_bytes,
        media.is_stalled()
    );
    println!(
        "adapter errors: fatal: {}  seek: {}  queue_full: {}  dropped_video: {}  dropped_audio: {}  last: {:?}",
        stats.fatal_errors,
        stats.seek_errors,
        stats.queue_full,
        stats.dropped_video_frames,
        stats.dropped_audio_blocks,
        media.last_error()
    );
    let counters = core.video_counters();
    println!(
        "queue: pushed: {}  accepted: {}  selected: {}  superseded: {}  late: {}  rejected: {}  dropped: {}  queued: {}  bytes: {}",
        counters.pushed,
        counters.accepted,
        counters.selected,
        counters.superseded,
        counters.late,
        counters.rejected,
        counters.superseded + counters.late + counters.rejected,
        core.video_queue_len(),
        core.video_queue_bytes(),
    );
    let _ = (selected, presented);

    for target in seeks {
        let events = core.command(PlaybackCommand::Seek(target));
        let generation = events
            .iter()
            .find_map(|event| match event {
                PlaybackEvent::SeekRequested(_, generation) => Some(*generation),
                _ => None,
            })
            .expect("SeekRequested missing");
        let completed = core.command(PlaybackCommand::CompleteSeek(generation));
        if !completed.contains(&PlaybackEvent::SeekCompleted) {
            eprintln!("seek {target}: not completed");
            run_errors += 1;
        }
        let outcome = media.stats().last_seek.expect("seek outcome missing");
        let after = Instant::now();
        let _ = core.run_for(Duration::from_millis(200));
        video.push_until(&mut core, outcome.target_seconds + 0.5);
        let _ = core.next_video_frame(after);
        let stats = media.stats();
        println!(
            "seek: target: {:.3}  actual: {:.3}  exact: {}  first_video_pts: {}  first_audio_pts: {}  preroll_dropped: {}",
            outcome.target_seconds,
            outcome.actual_seconds,
            outcome.exact,
            stats
                .first_video_pts_after_seek
                .map(|p| format!("{p:.3}"))
                .unwrap_or_else(|| "none".into()),
            outcome
                .first_audio_pts
                .map(|p| format!("{:.3}", p as f64 * media.audio_tick()))
                .unwrap_or_else(|| "none".into()),
            outcome.preroll_frames_discarded,
        );
        if stats
            .first_video_pts_after_seek
            .is_none_or(|pts| pts < outcome.target_seconds - 1.0 / 24.0 - 1e-4)
        {
            eprintln!("seek {target}: no first video PTS at target");
            run_errors += 1;
        }
    }

    let stats = media.stats();
    let errors = run_errors
        + (stats.demux_errors
            + stats.seek_errors
            + stats.queue_full
            + stats.dropped_video_frames
            + stats.dropped_audio_blocks) as usize;
    println!("errors: {errors}");
    if errors > 0 {
        std::process::exit(1);
    }
}

fn parse<T: std::str::FromStr>(value: &str, name: &str) -> T {
    value
        .parse()
        .unwrap_or_else(|_| panic!("bad {name}: {value}"))
}

fn print_stats(stats: &MediaStats, label: &str) {
    println!(
        "{label}: video_frames: {}  audio_blocks: {}  audio_frames: {}  first_video_pts: {}  last_video_pts: {}  first_audio_pts: {}  last_audio_pts: {}  demux_errors: {}",
        stats.video_frames,
        stats.audio_blocks,
        stats.audio_frames,
        fmt_opt(stats.first_video_pts),
        fmt_opt(stats.last_video_pts),
        fmt_opt(stats.first_audio_pts),
        fmt_opt(stats.last_audio_pts),
        stats.demux_errors,
    );
}

fn fmt_opt(value: Option<f64>) -> String {
    value
        .map(|v| format!("{v:.3}"))
        .unwrap_or_else(|| "none".into())
}

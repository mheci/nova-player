//! Audio-track switching through the playback adapter: channels/samples change,
//! video and seek state do not. Uses the same remuxed real-file fixtures as
//! `nova-media`'s tracks/subtitles tests.

use nova_media_playback::MediaSource;
use nova_playback::{AudioSource, VideoSource};
use std::path::PathBuf;
use std::sync::Once;

fn mute() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| std::env::set_var("NOVA_MUTE", "1"));
}

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../nova-media/tests/data/multi_audio_720p.mp4")
}

fn data_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name)
}

#[test]
fn unsupported_first_audio_track_does_not_make_the_source_silent() {
    mute();
    let path = data_path("ac3_first_aac_second.mkv");
    let media = MediaSource::open(path.to_str().unwrap()).unwrap();
    let tracks = media.tracks();
    assert_eq!(tracks.len(), 3);
    assert_ne!(
        tracks[1].codec, "aac",
        "first track must be the unsupported one"
    );
    assert_eq!(tracks[2].codec, "aac");
    assert_eq!(media.audio_tracks().len(), 2);
    // nova-media skips the AC3 track; the adapter must follow that selection.
    assert_eq!(media.channels(), 2);

    let mut audio = media.audio();
    let mut out = vec![0.0f32; 512 * 2];
    let mut produced = 0;
    for _ in 0..64 {
        produced += audio.produce(&mut out);
        if produced > 0 {
            break;
        }
    }
    assert!(produced > 0, "first unsupported audio track caused silence");
}

#[test]
fn selecting_audio_track_updates_channels_and_samples() {
    mute();
    let path = fixture();
    let media = MediaSource::open(path.to_str().unwrap()).unwrap();
    let tracks = media.audio_tracks();
    assert_eq!(tracks.len(), 2);
    assert_eq!(media.channels(), 2);

    let mut audio = media.audio();
    let mut out = vec![0.0f32; 512 * 8];
    let before = media.stats().audio_frames;
    let mut produced = 0;
    for _ in 0..64 {
        produced += audio.produce(&mut out);
        if produced > 0 {
            break;
        }
    }
    assert!(produced > 0);
    assert!(media.stats().audio_frames > before);
    let frames_before_switch = media.stats().audio_frames;

    media.select_audio_track(tracks[1].id).unwrap();
    assert_eq!(media.channels(), 8);
    assert_eq!(audio.channels(), 8);
    // The single pending block is the probe's first decoded block from the
    // newly selected track; queued blocks from the old track were dropped.
    assert!(media.pending().0 <= 1);

    let mut produced_after = 0;
    for _ in 0..64 {
        produced_after += audio.produce(&mut out);
        if produced_after > 0 {
            break;
        }
    }
    assert!(produced_after > 0, "no samples from the new track");
    assert!(media.stats().audio_frames > frames_before_switch);
}

#[test]
fn selecting_audio_track_preserves_video_and_seek_state() {
    mute();
    let path = fixture();
    let media = MediaSource::open(path.to_str().unwrap()).unwrap();
    let tracks = media.audio_tracks();
    let mut video = media.video();

    let mut before_seek = Vec::new();
    for _ in 0..8 {
        if let Some(frame) = video.next_frame().unwrap() {
            before_seek.push(frame.pts);
        }
    }
    assert!(!before_seek.is_empty());
    let video_frames_before = media.stats().video_frames;
    let first_video_pts = media.stats().first_video_pts;

    media.seek(1.0);
    let seek = media.stats().last_seek.unwrap();
    // Land the first post-seek frame before switching so the seek bookkeeping
    // is final; switching must not re-trigger or clear it.
    let after_seek = video.next_frame().unwrap().unwrap();
    let first_after_seek = media.stats().first_video_pts_after_seek;
    assert!(first_after_seek.is_some());
    assert!(after_seek.pts >= 1.0 - 0.1);

    media.select_audio_track(tracks[1].id).unwrap();

    let after = media.stats();
    assert_eq!(after.last_seek, Some(seek));
    assert_eq!(after.first_video_pts, first_video_pts);
    assert_eq!(after.first_video_pts_after_seek, first_after_seek);
    assert_eq!(after.seek_errors, 0);

    let mut last = after_seek.pts;
    for _ in 0..8 {
        if let Some(frame) = video.next_frame().unwrap() {
            assert!(frame.pts >= last - 1e-4, "video PTS went backwards");
            last = frame.pts;
        }
    }
    assert!(media.stats().video_frames > video_frames_before);
}

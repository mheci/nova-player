//! Audio-track selection and embedded subtitle extraction on real files.
//!
//! The fixtures are remuxes of the repository's own 720p H.264 and 1080p HEVC
//! clips: video and first AAC stream are copied unchanged, a second AAC stream
//! and text subtitle streams are added. Nothing here needs a display.

use nova_media::{extract_subtitles, MediaFile, MediaOutput, TrackKind};
use std::path::PathBuf;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name)
}

#[test]
fn audio_tracks_carry_language_channels_and_sample_rate() {
    let path = fixture("multi_audio_720p.mp4");
    let media = MediaFile::open(path.to_str().unwrap()).unwrap();
    let audio: Vec<_> = media
        .tracks()
        .iter()
        .filter(|t| matches!(t.kind, TrackKind::Audio))
        .collect();
    assert_eq!(audio.len(), 2, "expected two audio tracks");
    assert_eq!(media.audio_tracks().len(), 2);
    assert_eq!(audio[0].channels, Some(2));
    assert_eq!(audio[0].sample_rate, Some(48_000));
    // symphonia 0.6.1's isomp4 reader does not surface MP4 language tags.
    assert_eq!(audio[0].language.as_deref(), None);
    assert_eq!(audio[1].sample_rate, Some(48_000));
    assert_eq!(media.selected_audio_track(), Some(audio[0].id));

    let hevc = fixture("multi_1080p_hevc.mkv");
    let media = MediaFile::open(hevc.to_str().unwrap()).unwrap();
    let audio = media.audio_tracks();
    assert_eq!(audio.len(), 2);
    assert_eq!(audio[0].language.as_deref(), Some("eng"));
    assert_eq!(audio[1].language.as_deref(), Some("spa"));
    assert_eq!(audio[1].channels, Some(8));
}

#[test]
fn selecting_audio_track_changes_decoded_channels_without_old_track_samples() {
    let path = fixture("multi_audio_720p.mp4");
    let mut media = MediaFile::open(path.to_str().unwrap()).unwrap();
    let tracks = media.audio_tracks();
    let (stereo, surround) = (tracks[0].id, tracks[1].id);

    let mut first_channels = None;
    for _ in 0..512 {
        if let Some(MediaOutput::Audio(block)) = media.next_output().unwrap() {
            if block.track_id == stereo {
                first_channels = Some(block.channels);
                break;
            }
        }
    }
    assert_eq!(first_channels, Some(2));

    media.select_audio_track(surround).unwrap();
    assert_eq!(media.selected_audio_track(), Some(surround));
    let mut surround_block = None;
    for _ in 0..512 {
        if let Some(MediaOutput::Audio(block)) = media.next_output().unwrap() {
            assert_eq!(
                block.track_id, surround,
                "audio from the pre-switch track was decoded"
            );
            surround_block = Some(block);
            break;
        }
    }
    let block = surround_block.expect("no audio after switch");
    assert_eq!(block.channels, 8);
    assert!(block.samples.len() >= block.frames);
    assert!(block.sample_rate > 0);
}

#[test]
fn embedded_text_subtitles_decode_to_per_track_cues() {
    for (name, expected_tracks) in [("multi_audio_720p.mp4", 2), ("multi_1080p_hevc.mkv", 1)] {
        let path = fixture(name);
        let tracks = extract_subtitles(path.to_str().unwrap()).unwrap();
        assert_eq!(
            tracks.len(),
            expected_tracks,
            "{name}: subtitle track count"
        );
        for track in &tracks {
            assert!(
                !track.cues.is_empty(),
                "{name}: track {} has no cues",
                track.id
            );
            assert_eq!(track.cues.len(), 3, "{name}: cue count");
            assert_eq!(track.cues[0].start, 0.0);
            assert!((track.cues[0].end - 1.0).abs() < 1e-4);
            assert!(!track.cues[0].text.is_empty(), "{:?}", track.cues[0]);
        }
        if expected_tracks == 2 {
            assert_eq!(tracks[0].cues[0].text, "First English cue");
            assert_eq!(tracks[1].cues[0].text, "Primer subtítulo");
            assert!(
                !tracks[0]
                    .cues
                    .iter()
                    .any(|cue| cue.text.contains("subtítulo")),
                "cues from different subtitle tracks were mixed"
            );
        } else {
            assert_eq!(tracks[0].language.as_deref(), Some("eng"));
        }
    }
}

#[test]
fn mkv_ass_dialogue_cues_keep_only_the_text_field() {
    let path = fixture("ass_cues.mkv");
    let tracks = extract_subtitles(path.to_str().unwrap()).unwrap();
    assert_eq!(tracks.len(), 1, "expected one ASS subtitle track");
    assert_eq!(tracks[0].codec, "ass");
    let cues = &tracks[0].cues;
    assert_eq!(cues.len(), 4);
    let expected = [
        "First ASS cue",
        "{\\i1}Second{\\i0} ASS cue",
        "Hello, world {\\i1}styled{\\i0}",
        "{\\pos(10,20)}styled",
    ];
    for (cue, text) in cues.iter().zip(expected) {
        assert_eq!(cue.text, text);
        println!("ass cue {:.0}-{:.0}: {:?}", cue.start, cue.end, cue.text);
    }
    for (index, cue) in cues.iter().enumerate() {
        assert_eq!((cue.start, cue.end), (index as f64, index as f64 + 1.0));
        assert_eq!(cue.style, "Default");
    }
}

#[test]
fn subtitle_extraction_does_not_change_playback_position() {
    let path = fixture("multi_audio_720p.mp4");
    let mut media = MediaFile::open(path.to_str().unwrap()).unwrap();
    let first = media.next_output().unwrap().unwrap();
    let tracks = extract_subtitles(path.to_str().unwrap()).unwrap();
    assert_eq!(tracks.len(), 2);
    // The original reader is untouched: its next output is still the second
    // packet, not a rewound one.
    let second = media.next_output().unwrap().unwrap();
    assert_ne!(
        (first.track_id(), first.pts()),
        (second.track_id(), second.pts())
    );
}

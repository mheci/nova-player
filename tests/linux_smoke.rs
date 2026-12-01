//! Focused Linux/Wayland checks that do not depend on Windows path semantics.

#![cfg(not(windows))]

use std::path::PathBuf;
use std::time::Instant;

use nova_player::magnet_ui::{
    MagnetConfig, MagnetSession, MagnetSource, TorrentFileMeta, TorrentMetadata,
};
use nova_player::mini_player::TransportState;
use nova_player::smtc::PlaybackStatus;

const MAGNET: &str = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Picker.Test";

fn metadata() -> TorrentMetadata {
    TorrentMetadata {
        title: Some("Picker test".to_owned()),
        files: vec![
            TorrentFileMeta {
                index: 0,
                name: "readme.txt".to_owned(),
                size: 999,
            },
            TorrentFileMeta {
                index: 1,
                name: "feature.mp4".to_owned(),
                size: 100,
            },
            TorrentFileMeta {
                index: 2,
                name: "bonus.mkv".to_owned(),
                size: 200,
            },
            TorrentFileMeta {
                index: 3,
                name: "list.m3u".to_owned(),
                size: 50,
            },
        ],
    }
}

#[test]
fn magnet_file_selection_plays_and_queues_every_checked_file() {
    let source = MagnetSource::parse(MAGNET).expect("valid magnet");
    assert!(source.display().contains("btih"));
    let mut session = MagnetSession::new(MagnetConfig::default());
    session.paste(MAGNET).expect("park magnet");
    let fetch = session.begin_fetch().expect("fetch request");
    assert!(session.fetch_succeeded(fetch.id(), metadata()));
    assert!(matches!(
        session.state(),
        nova_player::magnet_ui::MagnetState::SelectingFiles { .. }
    ));

    // The largest playable file is selected first.
    assert_eq!(session.selected(), &[2]);
    assert!(session.toggle_file(1));
    assert_eq!(session.selected(), &[1, 2]);

    let request = session
        .confirm_selection(Instant::now())
        .expect("confirm selection");
    assert_eq!(request.file_indices, vec![1, 2]);
    assert_eq!(request.title, "Picker test");
}

#[test]
fn unplayable_files_cannot_be_selected() {
    let mut session = MagnetSession::new(MagnetConfig::default());
    session.paste(MAGNET).unwrap();
    let fetch = session.begin_fetch().unwrap();
    session.fetch_succeeded(fetch.id(), metadata());
    assert!(!session.toggle_file(0), "txt must stay unsupported");
    assert!(!session.toggle_file(3), "m3u must stay unsupported");
}

#[test]
fn mpris_status_tracks_transport_state() {
    let mut state = TransportState {
        title: "Feature".to_owned(),
        playing: true,
        current_track: Some(PathBuf::from("/media/feature.mkv")),
        ..TransportState::default()
    };
    assert_eq!(
        PlaybackStatus::from_transport(&state),
        PlaybackStatus::Playing
    );
    state.playing = false;
    assert_eq!(
        PlaybackStatus::from_transport(&state),
        PlaybackStatus::Paused
    );
    state.current_track = None;
    assert_eq!(
        PlaybackStatus::from_transport(&state),
        PlaybackStatus::Closed
    );
}

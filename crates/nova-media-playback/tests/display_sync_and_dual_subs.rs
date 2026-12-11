//! Integration tests for MPV-style `display-resample` cadence math,
//! `DisplaySyncConfig` session wiring, and dual/secondary subtitle selection.

use nova_media_playback::{
    display_sync_ratio, DisplaySyncConfig, MediaOpenOptions, MediaPlaybackSession,
};
use std::path::PathBuf;
use std::sync::Once;
use std::time::{Duration, Instant};

fn mute() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| std::env::set_var("NOVA_MUTE", "1"));
}

fn media_fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../nova-media/tests/data")
        .join(name)
}

#[test]
fn display_sync_ratio_cadence_math() {
    let film_23976 = 24_000.0 / 1001.0;
    let ntsc_2997 = 30_000.0 / 1001.0;

    // 23.976 fps -> 60 Hz (3:2 pulldown -> 24.0 fps => +0.1% speed = 1.001)
    let r60 = display_sync_ratio(film_23976, 60, 1, 5.0);
    assert!((r60 - 1.001).abs() < 1e-6, "23.976->60Hz got {r60}");

    // 23.976 fps -> 120 Hz (5:1 integer -> 24.0 fps => 1.001)
    let r120 = display_sync_ratio(film_23976, 120, 1, 5.0);
    assert!((r120 - 1.001).abs() < 1e-6, "23.976->120Hz got {r120}");

    // 23.976 fps -> 144 Hz (6:1 integer -> 24.0 fps => 1.001)
    let r144 = display_sync_ratio(film_23976, 144, 1, 5.0);
    assert!((r144 - 1.001).abs() < 1e-6, "23.976->144Hz got {r144}");

    // 23.976 fps -> 59.94 Hz (60000/1001): exact match -> 1.0
    let r5994 = display_sync_ratio(film_23976, 60_000, 1001, 5.0);
    assert!((r5994 - 1.0).abs() < 1e-9, "23.976->59.94Hz got {r5994}");

    // 29.97 fps -> 60 Hz (2:1 integer -> 30.0 fps => 1.001)
    let r29 = display_sync_ratio(ntsc_2997, 60, 1, 5.0);
    assert!((r29 - 1.001).abs() < 1e-6, "29.97->60Hz got {r29}");

    // 25.0 fps PAL -> 24 Hz (4% slowdown within 5% cap, rejected at 1% cap)
    let r_pal = display_sync_ratio(25.0, 24, 1, 5.0);
    assert!((r_pal - 0.96).abs() < 1e-9, "25->24Hz got {r_pal}");
    let r_pal_tight = display_sync_ratio(25.0, 24, 1, 1.0);
    assert!((r_pal_tight - 1.0).abs() < 1e-9);

    // 23.976 -> 60 Hz rejected when drift cap is below 0.1%.
    let r_too_tight = display_sync_ratio(film_23976, 60, 1, 0.05);
    assert!((r_too_tight - 1.0).abs() < 1e-9);

    // Exact integer matches stay at 1.0.
    assert!((display_sync_ratio(24.0, 120, 1, 5.0) - 1.0).abs() < 1e-9);
    assert!((display_sync_ratio(60.0, 120, 1, 5.0) - 1.0).abs() < 1e-9);
    assert!((display_sync_ratio(120.0, 60, 1, 5.0) - 1.0).abs() < 1e-9);

    // Invalid inputs safely return 1.0.
    assert_eq!(display_sync_ratio(0.0, 60, 1, 5.0), 1.0);
    assert_eq!(display_sync_ratio(-24.0, 60, 1, 5.0), 1.0);
    assert_eq!(display_sync_ratio(f64::NAN, 60, 1, 5.0), 1.0);
    assert_eq!(display_sync_ratio(24.0, 60, 0, 5.0), 1.0);
    assert_eq!(display_sync_ratio(24.0, 0, 1, 5.0), 1.0);
    assert_eq!(display_sync_ratio(24.0, 60, 1, 0.0), 1.0);
}

#[test]
fn playback_session_applies_display_sync_speed_ratio() {
    mute();
    let path = media_fixture("small_b.mp4");
    let opts = MediaOpenOptions::default().with_display_sync(DisplaySyncConfig::hz(120));
    let mut session =
        MediaPlaybackSession::open_session(path.to_str().unwrap(), opts).expect("open session");

    session.set_video_fps_hint(Some(24_000.0 / 1001.0));
    assert!(session.display_sync().enabled);
    assert_eq!(session.display_sync().refresh_hz(), Some(120.0));
    assert!((session.display_sync_ratio() - 1.001).abs() < 1e-6);
    assert!((session.speed() - 1.0).abs() < 1e-9);
    assert!((session.effective_speed() - 1.001).abs() < 1e-6);

    // Monotonic clock advances at effective display-synced speed.
    let t0 = Instant::now();
    session.seek_at(t0, 0.0);
    let pos = session.position_at(t0 + Duration::from_secs(10));
    assert!((pos - 10.01).abs() < 1e-4, "expected ~10.01s, got {pos}");

    // Disabling display sync returns ratio and effective speed to 1.0.
    session.set_display_sync_at(t0 + Duration::from_secs(10), DisplaySyncConfig::disabled());
    assert!((session.display_sync_ratio() - 1.0).abs() < 1e-9);
    assert!((session.effective_speed() - 1.0).abs() < 1e-9);
}

#[test]
fn playback_session_dual_subtitle_track_selection() {
    mute();
    let path = media_fixture("ass_cues.mkv");
    let mut session = MediaPlaybackSession::open(path.to_str().unwrap()).expect("open ass_cues");
    let sub_tracks = session.subtitle_tracks();
    assert!(!sub_tracks.is_empty());
    let sub_id = sub_tracks[0].id;

    assert_eq!(session.selected_secondary_subtitle_track(), None);

    session
        .select_subtitle_track(Some(sub_id))
        .expect("select primary subtitle");
    session
        .select_secondary_subtitle_track(Some(sub_id))
        .expect("select secondary subtitle");
    assert_eq!(session.selected_subtitle_track(), Some(sub_id));
    assert_eq!(session.selected_secondary_subtitle_track(), Some(sub_id));

    let (primary, secondary) = session
        .extract_dual_subtitles()
        .expect("extract dual subtitles");
    assert!(primary.is_some());
    assert!(secondary.is_some());
    assert!(!primary.unwrap().cues.is_empty());
    assert!(!secondary.unwrap().cues.is_empty());

    // Clear secondary subtitle track.
    session
        .select_secondary_subtitle_track(None)
        .expect("clear secondary subtitle");
    assert_eq!(session.selected_secondary_subtitle_track(), None);

    // Invalid subtitle track ID is rejected.
    assert!(session
        .select_secondary_subtitle_track(Some(999_999))
        .is_err());
}

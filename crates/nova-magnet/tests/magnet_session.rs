//! Local-only integration tests: no rqbit process, no network, no audio device.

mod support;

use nova_magnet::{
    GrowingMediaSource, MagnetConfig, MagnetError, MagnetLink, MagnetPhase, MagnetSession,
    RqbitBackend, TorrentBackend, TorrentFile, TorrentMeta,
};
use nova_source::{ByteSource, GrowingConfig, SeekableSourceReader, SourceError};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use support::{LoopbackRqbit, MockBackend, TempFile};

fn fixture() -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../nova-media/tests/data/small_b.mp4");
    fs::read(path).expect("read mp4 fixture")
}

fn magnet() -> MagnetLink {
    "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Secret&tr=udp://tracker.invalid/announce"
        .parse()
        .expect("valid magnet")
}

fn config() -> MagnetConfig {
    MagnetConfig {
        growing: GrowingConfig {
            timeout: Duration::from_secs(5),
            poll_interval: Duration::from_millis(10),
            ..GrowingConfig::default()
        },
        chunk_bytes: 256,
    }
}

fn backend(bytes: &[u8]) -> MockBackend {
    MockBackend {
        meta: TorrentMeta {
            id: 7,
            title: "Secret".to_owned(),
            files: vec![
                TorrentFile {
                    index: 0,
                    name: "readme.txt".to_owned(),
                    size: 16,
                },
                TorrentFile {
                    index: 1,
                    name: "video.mp4".to_owned(),
                    size: bytes.len() as u64,
                },
            ],
        },
        bytes: bytes.to_vec(),
        chunk: 128,
        delay: Duration::from_millis(5),
    }
}

#[test]
fn growing_file_waits_for_a_local_writer_and_stays_seekable() {
    std::env::set_var("NOVA_MUTE", "1");
    let bytes: Vec<u8> = (0..2048).map(|index| (index % 251) as u8).collect();
    let temp = TempFile::empty("writer");
    let source = Arc::new(
        nova_source::GrowingFileSource::open(
            temp.path(),
            GrowingConfig {
                timeout: Duration::from_secs(6),
                poll_interval: Duration::from_millis(10),
                ..GrowingConfig::default()
            },
        )
        .expect("open growing source"),
    );
    source.finalize_at(bytes.len() as u64).expect("finalize_at");

    let path = temp.path().to_path_buf();
    let data = bytes.clone();
    let writer = thread::spawn(move || {
        for chunk in data.chunks(512) {
            support::append_path(&path, chunk);
            thread::sleep(Duration::from_millis(20));
        }
    });

    let mut reader = GrowingMediaSource::new(
        SeekableSourceReader::new(Arc::clone(&source) as Arc<dyn nova_source::ByteSource>),
        source.len(),
    );
    let mut received = vec![0u8; bytes.len()];
    reader
        .read_exact(&mut received)
        .expect("read waits for appended bytes");
    assert_eq!(received, bytes);

    reader
        .seek(SeekFrom::Start(1024))
        .expect("seek on growing source");
    let mut middle = [0u8; 8];
    reader.read_exact(&mut middle).expect("read after seek");
    assert_eq!(&middle, &bytes[1024..1032]);

    reader
        .seek(SeekFrom::End(-8))
        .expect("seek from end on growing source");
    let mut tail = [0u8; 8];
    reader.read_exact(&mut tail).expect("read tail after seek");
    assert_eq!(&tail, &bytes[bytes.len() - 8..]);
    writer.join().expect("writer");
}

#[test]
fn metadata_flow_requires_explicit_selection_and_allows_reselect() {
    std::env::set_var("NOVA_MUTE", "1");
    let bytes = fixture();
    let mut session = MagnetSession::new(magnet(), backend(&bytes), config()).expect("session");
    assert_eq!(session.status().phase, MagnetPhase::Resolving);

    {
        let meta = session.resolve().expect("resolve metadata");
        assert_eq!(meta.title, "Secret");
        assert_eq!(meta.files.len(), 2);
    }
    assert_eq!(session.status().phase, MagnetPhase::Selecting);
    assert!(matches!(session.select(99), Err(MagnetError::NoSuchFile)));

    let first = session.select(1).expect("first selected file");
    assert!(!first.media().tracks().is_empty());

    // Re-selecting cancels the earlier download cleanly and opens a fresh temp file.
    let second = session.select(1).expect("re-selected file");
    assert!(!second.media().tracks().is_empty());
    assert!(matches!(
        session.status().phase,
        MagnetPhase::Streaming | MagnetPhase::Ready
    ));
}

#[test]
fn seeks_through_the_demuxer_while_bytes_are_still_arriving() {
    std::env::set_var("NOVA_MUTE", "1");
    let bytes = fixture();
    let mut session = MagnetSession::new(magnet(), backend(&bytes), config()).expect("session");
    session.resolve().expect("resolve metadata");
    let total = session.metadata().expect("metadata").files[1].size;
    let playback = session.select(1).expect("selected file");

    // The mock stream dribbles bytes out, so this seek has to wait for data.
    playback.seek(0.02);
    let stats = playback.media().stats();
    assert_eq!(stats.seek_errors, 0, "seek succeeded on the growing file");
    assert!(stats.last_seek.is_some(), "demuxer reported a seek outcome");
    assert!(playback.media().duration_seconds().is_some());

    let deadline = Instant::now() + Duration::from_secs(5);
    while playback.downloaded_bytes() < total && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(playback.downloaded_bytes(), total);
    assert_eq!(playback.download_error(), None);
    assert_eq!(session.status().phase, MagnetPhase::Ready);
}

#[test]
fn truncated_stream_cancels_growing_reader_without_waiting_for_timeout() {
    struct TruncatedBackend;
    struct EmptyEofSource;

    impl ByteSource for EmptyEofSource {
        fn len(&self) -> Option<u64> {
            Some(4096)
        }

        fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> Result<usize, SourceError> {
            Ok(0)
        }
    }

    impl TorrentBackend for TruncatedBackend {
        fn resolve(&self, _magnet: &MagnetLink) -> Result<TorrentMeta, MagnetError> {
            Ok(TorrentMeta {
                id: 1,
                title: "Broken".to_owned(),
                files: vec![TorrentFile {
                    index: 0,
                    name: "broken.mp4".to_owned(),
                    size: 4096,
                }],
            })
        }

        fn open_stream(
            &self,
            _meta: &TorrentMeta,
            _file: &TorrentFile,
        ) -> Result<Box<dyn ByteSource>, MagnetError> {
            Ok(Box::new(EmptyEofSource))
        }
    }

    std::env::set_var("NOVA_MUTE", "1");
    let slow_timeout = MagnetConfig {
        growing: GrowingConfig {
            timeout: Duration::from_secs(20),
            poll_interval: Duration::from_millis(20),
            ..GrowingConfig::default()
        },
        chunk_bytes: 256,
    };
    let mut session =
        MagnetSession::new(magnet(), TruncatedBackend, slow_timeout).expect("session");
    session.resolve().expect("resolve");
    let started = Instant::now();
    assert!(session.select(0).is_err());
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "failed stream should wake growing reader immediately, took {:?}",
        started.elapsed()
    );
}

#[test]
fn loopback_rqbit_http_metadata_and_stream_play_back() {
    std::env::set_var("NOVA_MUTE", "1");
    let bytes = fixture();
    let server = LoopbackRqbit::start(bytes.clone());
    let mut session =
        MagnetSession::new(magnet(), RqbitBackend::new(server.port()), config()).expect("session");
    let meta = session
        .resolve()
        .expect("resolve via loopback rqbit")
        .clone();
    assert_eq!(meta.title, "Video.mkv");
    assert_eq!(meta.files.len(), 1);
    assert_eq!(meta.files[0].size, bytes.len() as u64);

    let playback = session.select(meta.files[0].index).expect("selected file");
    playback.seek(0.02);
    assert_eq!(playback.media().stats().seek_errors, 0);

    let deadline = Instant::now() + Duration::from_secs(5);
    while playback.downloaded_bytes() < bytes.len() as u64 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(playback.downloaded_bytes(), bytes.len() as u64);
    assert_eq!(playback.download_error(), None);
}

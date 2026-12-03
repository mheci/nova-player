//! Local file and append-only growing-file tests.

mod support;

use nova_source::{
    ByteSource, FileSource, GrowingConfig, GrowingFileSource, SeekableSourceReader, SourceError,
};
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use support::{append_path, TempFile};

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|index| (index % 253) as u8).collect()
}

#[test]
fn file_source_reads_ranges() {
    let bytes = pattern(256 * 1024);
    let temp = TempFile::new("file", &bytes);
    let source = FileSource::open(temp.path()).expect("open file source");
    assert_eq!(source.len(), Some(bytes.len() as u64));

    let mut middle = [0u8; 100];
    assert_eq!(source.read_at(1000, &mut middle).unwrap(), 100);
    assert_eq!(&middle[..], &bytes[1000..1100]);

    let mut tail = [0u8; 100];
    assert_eq!(
        source.read_at(bytes.len() as u64 - 10, &mut tail).unwrap(),
        10
    );
    assert_eq!(&tail[..10], &bytes[bytes.len() - 10..]);

    let mut empty = [];
    assert_eq!(source.read_at(0, &mut empty).unwrap(), 0);
    assert_eq!(source.read_at(bytes.len() as u64, &mut tail).unwrap(), 0);
    assert_eq!(
        source.read_at(bytes.len() as u64 + 99, &mut tail).unwrap(),
        0
    );
}

#[test]
fn file_source_missing_path_is_not_leaked() {
    let error = FileSource::open("C:\\Users\\someone\\private\\secret-video.mkv").unwrap_err();
    assert!(!error.to_string().contains("secret-video"));
    assert!(!error.to_string().contains("private"));
}

#[test]
fn reader_works_with_symphonia_media_source_stream() {
    let bytes = pattern(4096);
    let temp = TempFile::new("symphonia", &bytes);
    let source = FileSource::open(temp.path()).expect("open file source");
    let reader = SeekableSourceReader::new(Arc::new(source));
    let mut stream =
        symphonia_core::io::MediaSourceStream::new(Box::new(reader), Default::default());

    assert_eq!(
        symphonia_core::io::MediaSource::byte_len(&stream),
        Some(4096)
    );
    stream.seek(SeekFrom::Start(4)).unwrap();
    let mut buf = [0u8; 8];
    stream.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, &bytes[4..12]);
}

#[test]
fn growing_source_waits_for_appended_bytes() {
    let temp = TempFile::empty("growing");
    let source = GrowingFileSource::open(
        temp.path(),
        GrowingConfig {
            timeout: Duration::from_secs(3),
            poll_interval: Duration::from_millis(5),
            ..GrowingConfig::default()
        },
    )
    .expect("open growing source");
    assert_eq!(source.len(), None);
    assert!(!source.is_finalized());

    let path = temp.path().to_path_buf();
    let writer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(30));
        append_path(&path, b"hello ");
        thread::sleep(Duration::from_millis(30));
        append_path(&path, b"world");
    });

    let mut buf = [0u8; 11];
    assert_eq!(source.read_at(0, &mut buf).unwrap(), 11);
    assert_eq!(&buf, b"hello world");
    writer.join().expect("writer");

    source.finalize().expect("finalize");
    assert_eq!(source.len(), Some(11));
    assert!(source.is_finalized());
    let mut eof = [0u8; 1];
    assert_eq!(source.read_at(11, &mut eof).unwrap(), 0);
}

#[test]
fn growing_source_eof_only_after_finalize() {
    let temp = TempFile::empty("eof");
    let source = GrowingFileSource::open(
        temp.path(),
        GrowingConfig {
            timeout: Duration::from_millis(80),
            poll_interval: Duration::from_millis(5),
            ..GrowingConfig::default()
        },
    )
    .expect("open growing source");

    let mut buf = [0u8; 4];
    let error = source.read_at(0, &mut buf).unwrap_err();
    assert!(matches!(error, SourceError::Timeout));
    assert!(!source.is_finalized());
    assert_eq!(source.len(), None);

    temp.append(b"data");
    source.finalize().expect("finalize");
    assert_eq!(source.len(), Some(4));
    assert_eq!(source.read_at(0, &mut buf).unwrap(), 4);
    assert_eq!(&buf, b"data");
    assert_eq!(source.read_at(4, &mut buf).unwrap(), 0);
}

#[test]
fn growing_cache_is_bounded() {
    let bytes = pattern(8192);
    let temp = TempFile::new("cache", &bytes);
    let source = GrowingFileSource::open(
        temp.path(),
        GrowingConfig {
            timeout: Duration::from_secs(1),
            max_cache_bytes: 1024,
            max_cache_entries: 4,
            ..GrowingConfig::default()
        },
    )
    .expect("open growing source");
    source.finalize().expect("finalize");

    for offset in (0..2048).step_by(256) {
        let mut buf = [0u8; 256];
        assert_eq!(source.read_at(offset as u64, &mut buf).unwrap(), 256);
        assert_eq!(&buf[..], &bytes[offset..offset + 256]);
        assert!(source.cached_bytes() <= 1024);
        assert!(source.cache_entries() <= 4);
    }

    let mut again = [0u8; 256];
    assert_eq!(source.read_at(0, &mut again).unwrap(), 256);
    assert_eq!(&again[..], &bytes[..256]);
}

#[test]
fn growing_finalize_at_waits_for_full_length() {
    let temp = TempFile::new("finalize-at", b"abcd");
    let source = GrowingFileSource::open(temp.path(), GrowingConfig::default())
        .expect("open growing source");
    source.finalize_at(8).expect("finalize at eight");

    let path = temp.path().to_path_buf();
    let writer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(30));
        append_path(&path, b"efgh");
    });

    let mut buf = [0u8; 8];
    assert_eq!(source.read_at(0, &mut buf).unwrap(), 8);
    assert_eq!(&buf, b"abcdefgh");
    writer.join().expect("writer");
    assert_eq!(source.len(), Some(8));
}

#[test]
fn growing_finalize_rejects_invalid_lengths() {
    let temp = TempFile::new("bad-final", b"abcd");
    let source = GrowingFileSource::open(temp.path(), GrowingConfig::default())
        .expect("open growing source");
    let error = source.finalize_at(2).unwrap_err();
    assert!(matches!(
        error,
        SourceError::InvalidFinalLength {
            current: 4,
            final_len: 2
        }
    ));

    source.finalize_at(4).expect("finalize at four");
    let error = source.finalize_at(8).unwrap_err();
    assert!(matches!(
        error,
        SourceError::AlreadyFinalized {
            existing: 4,
            requested: 8
        }
    ));
}

#[test]
fn growing_finalize_during_wait_returns_available_bytes() {
    let temp = TempFile::new("finalize-race", b"abcd");
    let source = Arc::new(
        GrowingFileSource::open(
            temp.path(),
            GrowingConfig {
                timeout: Duration::from_secs(2),
                poll_interval: Duration::from_millis(5),
                ..GrowingConfig::default()
            },
        )
        .expect("open growing source"),
    );
    let worker = {
        let source = Arc::clone(&source);
        thread::spawn(move || {
            let mut buf = [0u8; 8];
            source.read_at(0, &mut buf).map(|read| (read, buf))
        })
    };
    thread::sleep(Duration::from_millis(30));
    source.finalize().expect("finalize");
    let (read, buf) = worker.join().expect("worker").expect("read");
    assert_eq!(read, 4);
    assert_eq!(&buf[..4], b"abcd");
}

#[test]
fn growing_source_can_be_cancelled_while_waiting() {
    let temp = TempFile::empty("growing-cancel");
    let source = Arc::new(
        GrowingFileSource::open(
            temp.path(),
            GrowingConfig {
                timeout: Duration::from_secs(2),
                poll_interval: Duration::from_millis(5),
                ..GrowingConfig::default()
            },
        )
        .expect("open growing source"),
    );
    let worker = {
        let source = Arc::clone(&source);
        thread::spawn(move || {
            let mut buf = [0u8; 4];
            source.read_at(0, &mut buf)
        })
    };
    thread::sleep(Duration::from_millis(30));
    source.cancel();
    let result = worker.join().expect("worker");
    assert!(matches!(result, Err(SourceError::Cancelled)));
}

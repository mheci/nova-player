//! HTTP range source tests against a local `TcpListener` server.

mod support;

use nova_source::{ByteSource, HttpConfig, HttpRangeSource, SeekableSourceReader, SourceError};
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use support::{range_from_request, Response, Server, WriteMode};

fn body(len: usize) -> Vec<u8> {
    (0..len).map(|index| (index % 251) as u8).collect()
}

fn serve_range(request: &support::Request, body: &[u8]) -> Response {
    let Some((start, end)) = range_from_request(request, body.len()) else {
        return Response::new(416)
            .header("Content-Range", format!("bytes */{}", body.len()))
            .header("Content-Length", 0);
    };
    let slice = body[start..=end].to_vec();
    Response::new(206)
        .header(
            "Content-Range",
            format!("bytes {start}-{end}/{}", body.len()),
        )
        .header("Content-Length", slice.len())
        .body(slice)
}

#[test]
fn normal_range_reads_and_seek_adapter() {
    let bytes = body(1024);
    let served = bytes.clone();
    let server =
        Server::start(
            move |request| match (request.method.as_str(), request.path_only()) {
                ("HEAD", "/video") => Response::new(200)
                    .header("Content-Length", served.len())
                    .header("Accept-Ranges", "bytes"),
                ("GET", "/video") => serve_range(request, &served),
                _ => Response::new(404),
            },
        );

    let source = HttpRangeSource::open(server.url("/video")).expect("open range source");
    assert_eq!(source.len(), Some(1024));
    assert_eq!(source.label(), "http://127.0.0.1");

    let mut middle = [0u8; 100];
    assert_eq!(source.read_at(100, &mut middle).unwrap(), 100);
    assert_eq!(&middle[..], &bytes[100..200]);

    let mut tail = [0u8; 100];
    assert_eq!(source.read_at(1000, &mut tail).unwrap(), 24);
    assert_eq!(&tail[..24], &bytes[1000..]);

    let mut empty = [];
    assert_eq!(source.read_at(0, &mut empty).unwrap(), 0);
    assert_eq!(source.read_at(1024, &mut tail).unwrap(), 0);

    let mut reader = SeekableSourceReader::new(Arc::new(source));
    reader.seek(SeekFrom::Start(4)).unwrap();
    let mut head = [0u8; 4];
    reader.read_exact(&mut head).unwrap();
    assert_eq!(&head, &bytes[4..8]);

    assert_eq!(reader.seek(SeekFrom::End(-24)).unwrap(), 1000);
    let mut end = [0u8; 24];
    reader.read_exact(&mut end).unwrap();
    assert_eq!(&end, &bytes[1000..]);
}

#[test]
fn head_failure_falls_back_to_range_probe() {
    let bytes = body(1234);
    let served = bytes.clone();
    let server =
        Server::start(
            move |request| match (request.method.as_str(), request.path_only()) {
                ("HEAD", "/fallback") => Response::new(405),
                ("GET", "/fallback") => serve_range(request, &served),
                _ => Response::new(404),
            },
        );

    let source = HttpRangeSource::open(server.url("/fallback")).expect("open via range probe");
    assert_eq!(source.len(), Some(1234));
    let mut buf = [0u8; 32];
    assert_eq!(source.read_at(500, &mut buf).unwrap(), 32);
    assert_eq!(&buf[..], &bytes[500..532]);
}

#[test]
fn follows_redirect_chain() {
    let bytes = body(256);
    let served = bytes.clone();
    let server = Server::start(move |request| match request.path_only() {
        "/a" => Response::new(302).header("Location", "/b"),
        "/b" => Response::new(301).header("Location", "/c"),
        "/c" => match request.method.as_str() {
            "HEAD" => Response::new(200).header("Content-Length", served.len()),
            _ => serve_range(request, &served),
        },
        _ => Response::new(404),
    });

    let source = HttpRangeSource::open(server.url("/a")).expect("follow redirects");
    assert_eq!(source.len(), Some(256));
    let mut buf = [0u8; 16];
    assert_eq!(source.read_at(10, &mut buf).unwrap(), 16);
    assert_eq!(&buf[..], &bytes[10..26]);
    assert!(server.request_count() >= 4);
}

#[test]
fn head_403_or_404_falls_back_to_range_probe() {
    let bytes = body(1024);
    let served = bytes.clone();
    let server =
        Server::start(
            move |request| match (request.method.as_str(), request.path_only()) {
                ("HEAD", "/cdn403") => Response::new(403),
                ("HEAD", "/cdn404") => Response::new(404),
                ("GET", "/cdn403") | ("GET", "/cdn404") => serve_range(request, &served),
                _ => Response::new(404),
            },
        );

    for path in ["/cdn403", "/cdn404"] {
        let source = HttpRangeSource::open(server.url(path)).expect("open via GET fallback");
        assert_eq!(source.len(), Some(1024));
        let mut buf = [0u8; 16];
        assert_eq!(source.read_at(500, &mut buf).unwrap(), 16);
        assert_eq!(&buf[..], &bytes[500..516]);
    }
}

#[test]
fn redirect_to_unsupported_scheme_is_rejected() {
    let server =
        Server::start(|_| Response::new(302).header("Location", "ftp://example.com/video"));
    let error = HttpRangeSource::open(server.url("/start")).unwrap_err();
    assert!(matches!(error, SourceError::RedirectRejected("scheme")));
}

#[test]
fn redirect_to_userinfo_is_rejected() {
    let server = Server::start(|_| {
        Response::new(302).header("Location", "http://user:pass@127.0.0.1:1/video")
    });
    let error = HttpRangeSource::open(server.url("/start")).unwrap_err();
    assert!(matches!(error, SourceError::RedirectRejected("userinfo")));
}

#[test]
fn redirect_with_control_characters_is_rejected() {
    let server = Server::start(|_| Response::new(302).header("Location", "/bad path"));
    let error = HttpRangeSource::open(server.url("/start")).unwrap_err();
    assert!(matches!(
        error,
        SourceError::RedirectRejected("control characters")
    ));
}

#[test]
fn redirect_loop_stops_at_five_and_does_not_leak_url() {
    let server =
        Server::start(|_| Response::new(302).header("Location", "/loop?token=secret-token"));
    let error = HttpRangeSource::open(server.url("/loop?token=secret-token")).unwrap_err();
    assert!(matches!(error, SourceError::RedirectLimit));
    let text = error.to_string();
    assert!(!text.contains("secret-token"));
    assert!(!text.contains("/loop"));
}

#[test]
fn handles_416_and_learns_length() {
    let ten = body(10);
    let served = ten.clone();
    let server =
        Server::start(
            move |request| match (request.method.as_str(), request.path_only()) {
                ("HEAD", "/unknown") => Response::new(200).omit_content_length(),
                ("GET", "/unknown") => match range_from_request(request, 10) {
                    Some((0, 0)) => Response::new(200)
                        .omit_content_length()
                        .body(served.clone()),
                    Some((start, _)) if start >= 10 => Response::new(416)
                        .header("Content-Range", "bytes */10")
                        .header("Content-Length", 0),
                    Some(_) => serve_range(request, &served),
                    None => Response::new(416)
                        .header("Content-Range", "bytes */10")
                        .header("Content-Length", 0),
                },
                _ => Response::new(404),
            },
        );

    let source = HttpRangeSource::open(server.url("/unknown")).expect("open unknown length");
    assert_eq!(source.len(), None);
    let mut buf = [0u8; 4];
    assert_eq!(source.read_at(10, &mut buf).unwrap(), 0);
    assert_eq!(source.len(), Some(10));

    let mut all = [0u8; 10];
    assert_eq!(source.read_at(0, &mut all).unwrap(), 10);
    assert_eq!(&all[..], &ten[..]);
}

#[test]
fn rejects_short_body() {
    let server = Server::start(
        |request| match (request.method.as_str(), request.path_only()) {
            ("HEAD", "/short") => Response::new(200).header("Content-Length", 100),
            ("GET", "/short") => Response::new(206)
                .header("Content-Range", "bytes 0-99/100")
                .header("Content-Length", 100)
                .body(vec![7u8; 40])
                .write_mode(WriteMode::ShortBody),
            _ => Response::new(404),
        },
    );

    let source = HttpRangeSource::open(server.url("/short")).expect("open short source");
    let mut buf = [0u8; 100];
    let error = source.read_at(0, &mut buf).unwrap_err();
    match error {
        SourceError::ShortBody { expected, received } => {
            assert_eq!(expected, 100);
            assert!(received <= expected);
        }
        other => panic!("expected short body, got {other:?}"),
    }
}

#[test]
fn rejects_oversized_content_length() {
    let server = Server::start(
        |request| match (request.method.as_str(), request.path_only()) {
            ("HEAD", "/oversized") => Response::new(200).header("Content-Length", 100),
            ("GET", "/oversized") => Response::new(206)
                .header("Content-Range", "bytes 0-99/100")
                .header("Content-Length", 200)
                .body(vec![3u8; 100]),
            _ => Response::new(404),
        },
    );

    let source = HttpRangeSource::open(server.url("/oversized")).expect("open oversized source");
    let mut buf = [0u8; 100];
    let error = source.read_at(0, &mut buf).unwrap_err();
    assert!(matches!(error, SourceError::HeaderMismatch));
}

#[test]
fn rejects_wrong_content_range() {
    let server = Server::start(
        |request| match (request.method.as_str(), request.path_only()) {
            ("HEAD", "/bad-range") => Response::new(200).header("Content-Length", 100),
            ("GET", "/bad-range") => Response::new(206)
                .header("Content-Range", "bytes 1-100/100")
                .header("Content-Length", 100)
                .body(vec![0u8; 100]),
            _ => Response::new(404),
        },
    );

    let source = HttpRangeSource::open(server.url("/bad-range")).expect("open bad range source");
    let mut buf = [0u8; 100];
    let error = source.read_at(0, &mut buf).unwrap_err();
    assert!(matches!(error, SourceError::RangeMismatch));
}

#[test]
fn rejects_total_length_change() {
    let server = Server::start(
        |request| match (request.method.as_str(), request.path_only()) {
            ("HEAD", "/changed") => Response::new(200).header("Content-Length", 100),
            ("GET", "/changed") => Response::new(206)
                .header("Content-Range", "bytes 0-99/200")
                .header("Content-Length", 100)
                .body(vec![0u8; 100]),
            _ => Response::new(404),
        },
    );

    let source = HttpRangeSource::open(server.url("/changed")).expect("open changed source");
    let mut buf = [0u8; 100];
    let error = source.read_at(0, &mut buf).unwrap_err();
    assert!(matches!(
        error,
        SourceError::LengthMismatch {
            expected: 100,
            actual: 200
        }
    ));
}

#[test]
fn times_out_stalled_body() {
    let server = Server::start(
        |request| match (request.method.as_str(), request.path_only()) {
            ("HEAD", "/slow") => Response::new(200).header("Content-Length", 100),
            ("GET", "/slow") => Response::new(206)
                .header("Content-Range", "bytes 0-99/100")
                .header("Content-Length", 100)
                .body(vec![1u8; 100])
                .write_mode(WriteMode::Stall(Duration::from_millis(800))),
            _ => Response::new(404),
        },
    );

    let config = HttpConfig {
        timeout: Duration::from_millis(200),
        connect_timeout: Duration::from_millis(200),
        max_read: nova_source::MAX_READ,
    };
    let source =
        HttpRangeSource::open_with_config(server.url("/slow"), config).expect("open slow source");
    let mut buf = [0u8; 100];
    let error = source.read_at(0, &mut buf).unwrap_err();
    assert!(matches!(error, SourceError::Timeout), "{error:?}");
}

#[test]
fn cancellation_interrupts_in_flight_read() {
    let bytes = body(64 * 1024);
    let served = bytes.clone();
    let server =
        Server::start(
            move |request| match (request.method.as_str(), request.path_only()) {
                ("HEAD", "/stream") => Response::new(200).header("Content-Length", served.len()),
                ("GET", "/stream") => {
                    let (start, end) = range_from_request(request, served.len()).expect("range");
                    let slice = served[start..=end].to_vec();
                    Response::new(206)
                        .header(
                            "Content-Range",
                            format!("bytes {start}-{end}/{}", served.len()),
                        )
                        .header("Content-Length", slice.len())
                        .body(slice)
                        .write_mode(WriteMode::Chunks {
                            size: 1024,
                            delay: Duration::from_millis(5),
                        })
                }
                _ => Response::new(404),
            },
        );

    let source = Arc::new(HttpRangeSource::open(server.url("/stream")).expect("open stream"));
    let worker = {
        let source = Arc::clone(&source);
        thread::spawn(move || {
            let mut buf = vec![0u8; 64 * 1024];
            source.read_at(0, &mut buf)
        })
    };
    thread::sleep(Duration::from_millis(80));
    source.cancel();
    let result = worker.join().expect("worker");
    assert!(matches!(result, Err(SourceError::Cancelled)));
    assert!(matches!(
        source.read_at(0, &mut [0u8; 1]),
        Err(SourceError::Cancelled)
    ));
}

#[test]
fn handles_200_only_at_offset_zero() {
    let bytes = body(64);
    let served = bytes.clone();
    let server =
        Server::start(
            move |request| match (request.method.as_str(), request.path_only()) {
                ("HEAD", "/plain") => Response::new(200).omit_content_length(),
                ("GET", "/plain") => Response::new(200).body(served.clone()),
                _ => Response::new(404),
            },
        );

    let source = HttpRangeSource::open(server.url("/plain")).expect("open 200 source");
    assert_eq!(source.len(), Some(64));
    let mut buf = [0u8; 64];
    assert_eq!(source.read_at(0, &mut buf).unwrap(), 64);
    assert_eq!(&buf[..], &bytes[..]);

    let mut offset = [0u8; 4];
    let error = source.read_at(10, &mut offset).unwrap_err();
    assert!(matches!(error, SourceError::RangeIgnored));
}

//! Local-only test helpers: temp files and a slow in-memory byte source.

#![allow(dead_code)]

use nova_magnet::{MagnetError, MagnetLink, TorrentBackend, TorrentFile, TorrentMeta};
use nova_source::{ByteSource, SourceError};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

pub struct TempFile {
    path: PathBuf,
}

impl TempFile {
    pub fn empty(name: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir();
        let pid = std::process::id();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        for _ in 0..64 {
            let id = COUNTER.fetch_add(1, Ordering::SeqCst);
            let path = base.join(format!("nova-magnet-{pid}-{nanos:x}-{id}-{name}"));
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(_) => return Self { path },
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("create temp file failed: {err}"),
            }
        }
        panic!("exhausted temp file creation attempts");
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn append(&self, bytes: &[u8]) {
        let mut file = OpenOptions::new()
            .append(true)
            .open(&self.path)
            .expect("open temp file for append");
        file.write_all(bytes).expect("append temp file");
        file.flush().expect("flush temp file");
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub fn append_path(path: &Path, bytes: &[u8]) {
    let mut file = OpenOptions::new()
        .append(true)
        .open(path)
        .expect("open temp file for append");
    file.write_all(bytes).expect("append temp file");
    file.flush().expect("flush temp file");
}

/// Mock metadata plus a byte stream that dribbles bytes out, so the session's
/// downloader keeps the growing file behind the demuxer for a little while.
pub struct MockBackend {
    pub meta: TorrentMeta,
    pub bytes: Vec<u8>,
    pub chunk: usize,
    pub delay: Duration,
}

impl TorrentBackend for MockBackend {
    fn resolve(&self, magnet: &MagnetLink) -> Result<TorrentMeta, MagnetError> {
        assert_eq!(format!("{magnet:?}"), "<magnet>");
        Ok(self.meta.clone())
    }

    fn open_stream(
        &self,
        _meta: &TorrentMeta,
        _file: &TorrentFile,
    ) -> Result<Box<dyn ByteSource>, MagnetError> {
        Ok(Box::new(SlowSource {
            bytes: self.bytes.clone(),
            chunk: self.chunk.max(1),
            delay: self.delay,
            cancelled: Arc::new(AtomicBool::new(false)),
        }))
    }
}

struct SlowSource {
    bytes: Vec<u8>,
    chunk: usize,
    delay: Duration,
    cancelled: Arc<AtomicBool>,
}

impl ByteSource for SlowSource {
    fn len(&self) -> Option<u64> {
        Some(self.bytes.len() as u64)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, SourceError> {
        if self.cancelled.load(Ordering::SeqCst) {
            return Err(SourceError::Cancelled);
        }
        std::thread::sleep(self.delay);
        if self.cancelled.load(Ordering::SeqCst) {
            return Err(SourceError::Cancelled);
        }
        if offset >= self.bytes.len() as u64 {
            return Ok(0);
        }
        let start = offset as usize;
        let end = (start + buf.len().min(self.chunk)).min(self.bytes.len());
        buf[..end - start].copy_from_slice(&self.bytes[start..end]);
        Ok(end - start)
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }
}

/// Minimal loopback server speaking the rqbit endpoints this crate uses:
/// `POST /torrents` for metadata and ranged `GET /torrents/{id}/stream/{idx}`.
pub struct LoopbackRqbit {
    port: u16,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl LoopbackRqbit {
    pub fn start(bytes: Vec<u8>) -> Self {
        use std::net::TcpListener;

        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback rqbit");
        let port = listener.local_addr().expect("rqbit addr").port();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let worker = std::thread::spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let Some((method, path, headers)) = read_request(&mut stream) else {
                    continue;
                };
                if method == "POST" && path.starts_with("/torrents?") {
                    let json = format!(
                        "{{\"id\":7,\"details\":{{\"name\":\"Video.mkv\",\"files\":[{{\"name\":\"video.mp4\",\"length\":{},\"included\":true}}]}}}}",
                        bytes.len()
                    );
                    write_response(&mut stream, 200, &[], json.as_bytes());
                } else if method == "HEAD" && path.contains("/stream/") {
                    let len = bytes.len().to_string();
                    write_head(&mut stream, 200, &[("Content-Length", len.as_str())]);
                } else if method == "GET" && path.contains("/stream/") {
                    let range = headers
                        .iter()
                        .find(|(name, _)| name.eq_ignore_ascii_case("range"))
                        .and_then(|(_, value)| parse_range(value, bytes.len()))
                        .unwrap_or((0, bytes.len()));
                    let (start, end) = range;
                    let content_range = format!("bytes {start}-{}/{}", end - 1, bytes.len());
                    write_response(
                        &mut stream,
                        206,
                        &[
                            ("Content-Length", &(end - start).to_string()),
                            ("Content-Range", &content_range),
                        ],
                        &bytes[start..end],
                    );
                } else {
                    write_response(&mut stream, 404, &[], b"not found");
                }
            }
        });
        Self {
            port,
            stop,
            worker: Some(worker),
        }
    }

    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for LoopbackRqbit {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

type Request = (String, String, Vec<(String, String)>);

fn read_request(stream: &mut std::net::TcpStream) -> Option<Request> {
    use std::io::Read;

    let mut data = Vec::new();
    let mut chunk = [0u8; 1024];
    let header_end = loop {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            return None;
        }
        data.extend_from_slice(&chunk[..read]);
        if let Some(position) = data.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
        if data.len() > 64 * 1024 {
            return None;
        }
    };
    let head = String::from_utf8_lossy(&data[..header_end]);
    let mut lines = head.lines();
    let request = lines.next()?.split_whitespace().collect::<Vec<_>>();
    let (method, path) = (request.first()?.to_string(), request.get(1)?.to_string());
    let headers = lines
        .take_while(|line| !line.is_empty())
        .filter_map(|line| {
            line.split_once(':')
                .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        })
        .collect::<Vec<_>>();
    let body_len = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    while data.len() < header_end + body_len {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            break;
        }
        data.extend_from_slice(&chunk[..read]);
    }
    Some((method, path, headers))
}

fn parse_range(value: &str, len: usize) -> Option<(usize, usize)> {
    let (start, end) = value.strip_prefix("bytes=")?.split_once('-')?;
    let start = start.parse::<usize>().ok()?;
    let end = if end.is_empty() {
        len
    } else {
        end.parse::<usize>().ok()?.saturating_add(1).min(len)
    };
    (start < len && start < end).then_some((start, end))
}

fn write_head(stream: &mut std::net::TcpStream, status: u16, headers: &[(&str, &str)]) {
    let mut head = format!("HTTP/1.1 {status} Status\r\n");
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("Connection: close\r\n\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.flush();
}

fn write_response(
    stream: &mut std::net::TcpStream,
    status: u16,
    headers: &[(&str, &str)],
    body: &[u8],
) {
    let mut head = format!(
        "HTTP/1.1 {status} Status\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("Connection: close\r\n\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

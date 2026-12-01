//! Magnet streaming through a local rqbit sidecar.
//!
//! rqbit exposes the torrent as a local HTTP range stream, so the native
//! FFmpeg engine can play it like any other URL while it downloads.
//! The server is loopback-only and is killed when the player exits.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::magnet_ui::TorrentFileMeta;
use crate::runtime;

const READY_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(180);
#[cfg(windows)]
const RQBIT_NAME: &str = "rqbit.exe";
#[cfg(not(windows))]
const RQBIT_NAME: &str = "rqbit";

pub struct TorrentServer {
    child: Child,
    port: u16,
    // Only read by the local two-server streaming test.
    #[cfg_attr(not(test), allow(dead_code))]
    peer_port: u16,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TorrentStream {
    pub url: String,
    pub title: String,
}

/// Metadata needed to let the user choose files before playback starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentResolved {
    pub id: u64,
    pub title: String,
    pub files: Vec<TorrentFileMeta>,
}

impl Drop for TorrentServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl TorrentServer {
    pub fn start() -> Result<Self, String> {
        let dir = cache_dir()?;
        Self::start_in(&dir, false)
    }

    fn start_in(dir: &Path, allow_create: bool) -> Result<Self, String> {
        let exe = find_rqbit().ok_or_else(|| {
            "rqbit was not found. Install it next to the player or set NOVA_RQBIT.".to_owned()
        })?;
        std::fs::create_dir_all(dir).map_err(|e| format!("create torrent cache: {e}"))?;
        let port = free_port()?;
        let peer_port = free_port()?;
        let mut cmd = Command::new(exe);
        cmd.args([
            "--http-api-listen-addr",
            &format!("127.0.0.1:{port}"),
            // Another player or torrent client may own rqbit's default 4240
            // listener, so give the sidecar its own peer port.
            "--listen-port",
            &peer_port.to_string(),
            "--disable-dht-persistence",
            "--disable-upnp-port-forward",
        ])
        .args(if allow_create {
            vec!["--http-api-allow-create"]
        } else {
            Vec::new()
        })
        .arg("server")
        .arg("start")
        .arg(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let child = cmd.spawn().map_err(|e| format!("start rqbit: {e}"))?;
        let server = Self {
            child,
            port,
            peer_port,
        };
        server.wait_ready()?;
        Ok(server)
    }

    fn wait_ready(&self) -> Result<(), String> {
        let deadline = Instant::now() + READY_TIMEOUT;
        while Instant::now() < deadline {
            if request(self.port, "GET", "/", None).is_ok() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Err("rqbit server did not start".to_owned())
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Add a magnet and return the HTTP stream for its largest media file.
    pub fn add_magnet(&self, magnet: &str) -> Result<TorrentStream, String> {
        add_magnet(self.port, magnet)
    }

    /// Resolve a magnet without starting playback so the user can pick files.
    pub fn resolve(&self, magnet: &str) -> Result<TorrentResolved, String> {
        resolve_magnet(self.port, magnet)
    }
}

/// Add a magnet to an already running server. Safe to call from a worker thread;
/// metadata resolution can take a while on a slow swarm.
pub fn add_magnet(port: u16, magnet: &str) -> Result<TorrentStream, String> {
    let resolved = resolve_magnet(port, magnet)?;
    let title = resolved.title.clone();
    let file = resolved
        .files
        .iter()
        .filter(|file| is_media_name(&file.name))
        .max_by_key(|file| file.size)
        .ok_or_else(|| "torrent has no media".to_owned())?;
    Ok(TorrentStream {
        url: stream_url(port, resolved.id, file.index),
        title,
    })
}

/// Add a magnet and return every file's metadata. Safe to call from a worker
/// thread; the caller chooses which stream index to play or queue.
pub fn resolve_magnet(port: u16, magnet: &str) -> Result<TorrentResolved, String> {
    // Optional peer injection is useful on networks where DHT/trackers are
    // blocked; it also makes the end-to-end test independent of the DHT.
    let peers: Vec<SocketAddr> = std::env::var("NOVA_TORRENT_PEERS")
        .unwrap_or_default()
        .split(',')
        .filter_map(|peer| peer.trim().parse().ok())
        .collect();
    resolve_with_peers(port, magnet, &peers)
}

fn resolve_with_peers(
    port: u16,
    magnet: &str,
    peers: &[SocketAddr],
) -> Result<TorrentResolved, String> {
    let mut path = "/torrents?overwrite=true".to_owned();
    if !peers.is_empty() {
        let list = peers
            .iter()
            .map(|peer| peer.to_string())
            .collect::<Vec<_>>()
            .join(",");
        path.push_str(&format!("&initial_peers={list}"));
    }
    let body = request(port, "POST", &path, Some(magnet.as_bytes()))?;
    let json: Value =
        serde_json::from_slice(&body).map_err(|e| format!("torrent metadata: {e}"))?;
    parse_resolved(&json)
}

fn parse_resolved(json: &Value) -> Result<TorrentResolved, String> {
    let id = json["id"]
        .as_u64()
        .or_else(|| json["details"]["id"].as_u64())
        .ok_or_else(|| "torrent was not added".to_owned())?;
    let files = json["details"]["files"]
        .as_array()
        .ok_or_else(|| "torrent has no files".to_owned())?
        .iter()
        .enumerate()
        .filter(|(_, file)| file["included"].as_bool().unwrap_or(true))
        .filter_map(|(index, file)| {
            let name = file["name"].as_str()?;
            if name.is_empty() {
                return None;
            }
            Some(TorrentFileMeta {
                index,
                name: name.to_owned(),
                size: file["length"].as_u64().unwrap_or(0),
            })
        })
        .collect::<Vec<_>>();
    if files.is_empty() {
        return Err("torrent has no files".to_owned());
    }
    let raw_title = json["details"]["name"]
        .as_str()
        .or_else(|| json["name"].as_str())
        .unwrap_or("Magnet stream");
    let title = if is_media_name(raw_title) {
        Path::new(raw_title)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or(raw_title)
            .to_owned()
    } else {
        raw_title.to_owned()
    };
    Ok(TorrentResolved { id, title, files })
}

/// rqbit streams one selected file at a time; the file index is its position in
/// the resolved file list.
pub fn stream_url(port: u16, id: u64, index: usize) -> String {
    format!("http://127.0.0.1:{port}/torrents/{id}/stream/{index}")
}

fn is_media_name(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| {
            let ext = ext.to_ascii_lowercase();
            ext != "m3u" && ext != "m3u8" && crate::player::MEDIA_EXTS.contains(&ext.as_str())
        })
        .unwrap_or(false)
}

fn free_port() -> Result<u16, String> {
    let listener =
        TcpListener::bind("127.0.0.1:0").map_err(|e| format!("reserve torrent port: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("reserve torrent port: {e}"))?
        .port();
    drop(listener);
    Ok(port)
}

pub fn cache_dir() -> Result<PathBuf, String> {
    if let Some(dir) = std::env::var_os("NOVA_TORRENT_DIR") {
        return Ok(PathBuf::from(dir));
    }
    Ok(crate::app_dirs::cache_dir()
        .join("nova-player")
        .join("torrents"))
}

pub fn find_rqbit() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("NOVA_RQBIT").map(PathBuf::from) {
        if path.is_file() {
            return Some(path);
        }
    }
    let exe = std::env::current_exe().ok()?;
    if let Some(path) = runtime::bundled_tool(&exe, RQBIT_NAME) {
        return Some(path);
    }
    if let Some(dir) = exe.parent() {
        let path = dir.join(RQBIT_NAME);
        if path.is_file() {
            return Some(path);
        }
        let path = dir.join("vendor").join(RQBIT_NAME);
        if path.is_file() {
            return Some(path);
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let path = dir.join(RQBIT_NAME);
            if path.is_file() {
                return Some(path);
            }
        }
    }
    None
}

fn request(port: u16, method: &str, path: &str, body: Option<&[u8]>) -> Result<Vec<u8>, String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))
        .map_err(|e| format!("rqbit: {e}"))?;
    stream
        .set_read_timeout(Some(REQUEST_TIMEOUT))
        .map_err(|e| format!("rqbit: {e}"))?;
    stream
        .set_write_timeout(Some(REQUEST_TIMEOUT))
        .map_err(|e| format!("rqbit: {e}"))?;
    let body = body.unwrap_or_default();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .map_err(|e| format!("rqbit: {e}"))?;
    stream.write_all(body).map_err(|e| format!("rqbit: {e}"))?;
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .map_err(|e| format!("rqbit: {e}"))?;
    parse_response(&response)
}

fn parse_response(response: &[u8]) -> Result<Vec<u8>, String> {
    let split = response
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "rqbit: malformed response".to_owned())?;
    let head = String::from_utf8_lossy(&response[..split]);
    let mut lines = head.lines();
    let status = lines.next().unwrap_or_default();
    if !status.contains(" 200 ") {
        return Err(format!("rqbit: {status}"));
    }
    let chunked = lines.any(|line| {
        let line = line.to_ascii_lowercase();
        line.starts_with("transfer-encoding:") && line.contains("chunked")
    });
    let body = &response[split + 4..];
    if !chunked {
        return Ok(body.to_vec());
    }
    let mut out = Vec::new();
    let mut rest = body;
    loop {
        let line_end = rest
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| "rqbit: malformed chunk".to_owned())?;
        let size_text = String::from_utf8_lossy(&rest[..line_end]);
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| "rqbit: malformed chunk size".to_owned())?;
        rest = &rest[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        if rest.len() < size + 2 {
            return Err("rqbit: truncated chunk".to_owned());
        }
        out.extend_from_slice(&rest[..size]);
        rest = &rest[size + 2..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn resolves_every_included_file_for_selection() {
        let json: Value = serde_json::from_str(
            r#"{
                "id": 7,
                "details": {
                    "name": "Feature.2026.1080p.mkv",
                    "files": [
                        {"name":"sample.mkv","length":10,"included":true},
                        {"name":"feature.mp4","length":900,"included":true},
                        {"name":"extras.mp4","length":5000,"included":false},
                        {"name":"readme.txt","length":9999,"included":true}
                    ]
                }
            }"#,
        )
        .unwrap();
        let resolved = parse_resolved(&json).unwrap();
        assert_eq!(resolved.id, 7);
        assert_eq!(resolved.title, "Feature.2026.1080p");
        assert_eq!(resolved.files.len(), 3);
        assert_eq!(
            resolved
                .files
                .iter()
                .map(|file| (file.index, file.name.as_str(), file.size))
                .collect::<Vec<_>>(),
            vec![
                (0, "sample.mkv", 10),
                (1, "feature.mp4", 900),
                (3, "readme.txt", 9999),
            ]
        );
        assert_eq!(
            stream_url(9, 7, 1),
            "http://127.0.0.1:9/torrents/7/stream/1"
        );
    }

    #[test]
    fn parses_fixed_and_chunked_http_bodies() {
        let fixed = b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabc";
        assert_eq!(parse_response(fixed).unwrap(), b"abc");
        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n";
        assert_eq!(parse_response(chunked).unwrap(), b"abc");
        let missing = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n";
        assert!(parse_response(missing).is_err());
    }

    #[test]
    fn missing_rqbit_is_a_clear_error() {
        if find_rqbit().is_some() {
            return;
        }
        assert!(TorrentServer::start().is_err());
    }

    #[test]
    #[ignore = "requires NOVA_RQBIT and NOVA_TEST_MAGNET with network access"]
    fn real_magnet_resolves_to_a_stream() {
        let Some(magnet) = std::env::var_os("NOVA_TEST_MAGNET") else {
            return;
        };
        let magnet = crate::url_prompt::normalize_magnet(&magnet.to_string_lossy());
        let Some(_) = find_rqbit() else {
            eprintln!("skipping: rqbit.exe not found");
            return;
        };
        let server = TorrentServer::start().expect("start rqbit");
        let stream = server.add_magnet(&magnet).expect("resolve public magnet");
        assert!(stream.url.contains("/stream/"), "{}", stream.url);
        assert!(!stream.title.is_empty());
        eprintln!("resolved stream: {}", stream.url);

        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            let info = crate::probe::probe(Path::new(&stream.url));
            if info.has_video || info.has_audio {
                eprintln!(
                    "probe: {}x{} duration={:.1}s video={} audio={}",
                    info.width, info.height, info.duration, info.has_video, info.has_audio
                );
                break;
            }
            assert!(
                Instant::now() < deadline,
                "rqbit stream did not become probeable"
            );
            std::thread::sleep(Duration::from_secs(2));
        }
    }

    /// Drives a real rqbit server: create+seed a torrent, add its magnet, stream
    /// the bytes back. Skips when rqbit is not available.
    #[test]
    fn local_magnet_stream_round_trip() {
        let Some(_) = find_rqbit() else {
            eprintln!("skipping: rqbit.exe not found");
            return;
        };
        let dir = std::env::temp_dir().join(format!("nova-torrent-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let media = dir.join("clip.mp4");
        let bytes = b"nova torrent streaming fixture";
        fs::write(&media, bytes).unwrap();

        // Seed on one server, then resolve and stream the magnet on a second
        // server the way the player does. A local initial peer makes the test
        // independent of the public DHT.
        let seeder = TorrentServer::start_in(&dir.join("seeder"), true).unwrap();
        let magnet = request(
            seeder.port,
            "POST",
            "/torrents/create?output=magnet",
            Some(media.to_string_lossy().as_bytes()),
        )
        .unwrap();
        let magnet = String::from_utf8(magnet).unwrap();
        let player = TorrentServer::start_in(&dir.join("player"), false).unwrap();
        let peers = [SocketAddr::from(([127, 0, 0, 1], seeder.peer_port))];
        let resolved = resolve_with_peers(player.port, magnet.trim(), &peers).unwrap();
        assert_eq!(resolved.files.len(), 1);
        assert_eq!(resolved.files[0].index, 0);
        let stream = stream_url(player.port, resolved.id, resolved.files[0].index);
        assert!(stream.contains("/stream/0"), "{stream}");
        let rest = stream.trim_start_matches("http://127.0.0.1:");
        let (port, path) = rest.split_once('/').unwrap();
        let served = request(port.parse().unwrap(), "GET", &format!("/{path}"), None).unwrap();
        assert_eq!(served, bytes);
        drop(player);
        drop(seeder);
        let _ = fs::remove_dir_all(&dir);
    }
}

//! Torrent metadata and stream backends.
//!
//! [`RqbitBackend`] talks to a running local rqbit HTTP API (loopback only).
//! It never logs the magnet, tracker list, or stream URL; HTTP labels come
//! from `nova_source::redact`. Tests substitute a metadata/stream mock.

use crate::error::MagnetError;
use crate::MagnetLink;
use nova_source::{redact, ByteSource, HttpRangeSource};
use serde_json::Value;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(180);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// One file in the resolved torrent. `index` is rqbit's stream file index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TorrentFile {
    pub index: usize,
    pub name: String,
    pub size: u64,
}

/// Metadata needed before the user chooses which file to play.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TorrentMeta {
    pub id: u64,
    pub title: String,
    pub files: Vec<TorrentFile>,
}

/// Metadata resolution and byte stream for one torrent.
pub trait TorrentBackend: Send + Sync {
    /// Resolve the magnet, blocking until metadata is available.
    fn resolve(&self, magnet: &MagnetLink) -> Result<TorrentMeta, MagnetError>;

    /// Open the rqbit stream (or a local file) for the chosen file.
    fn open_stream(
        &self,
        meta: &TorrentMeta,
        file: &TorrentFile,
    ) -> Result<Box<dyn ByteSource>, MagnetError>;
}

/// Backend for an rqbit HTTP API listening on loopback.
///
/// The caller owns the rqbit process; pass its API port. rqbit's
/// `POST /torrents` blocks until metadata resolves, and its
/// `GET /torrents/{id}/stream/{index}` serves ranged bytes.
pub struct RqbitBackend {
    port: u16,
}

impl RqbitBackend {
    pub fn new(port: u16) -> Self {
        Self { port }
    }

    /// Redacted label for the loopback API, safe in logs.
    pub fn label(&self) -> String {
        redact::redact_url(&format!("http://127.0.0.1:{}", self.port))
    }
}

impl TorrentBackend for RqbitBackend {
    fn resolve(&self, magnet: &MagnetLink) -> Result<TorrentMeta, MagnetError> {
        if self.port == 0 {
            return Err(MagnetError::Backend("invalid rqbit port"));
        }
        log::info!("nova-magnet: resolving <magnet> via {}", self.label());
        let body = request(
            self.port,
            "POST",
            "/torrents?overwrite=true",
            Some(magnet.as_str().as_bytes()),
        )?;
        let json: Value =
            serde_json::from_slice(&body).map_err(|_| MagnetError::Backend("invalid metadata"))?;
        // Some rqbit versions omit file details from the add response; refetch
        // them from the same loopback API before asking the user to choose.
        let meta = match parse_meta(&json) {
            Err(MagnetError::Backend("torrent has no files")) => {
                let id = json["id"]
                    .as_u64()
                    .or_else(|| json["details"]["id"].as_u64())
                    .ok_or(MagnetError::Backend("torrent has no id"))?;
                let body = request(self.port, "GET", &format!("/torrents/{id}"), None)?;
                let details: Value = serde_json::from_slice(&body)
                    .map_err(|_| MagnetError::Backend("invalid metadata"))?;
                parse_meta(&details)?
            }
            other => other?,
        };
        log::info!(
            "nova-magnet: resolved <magnet> with {} files",
            meta.files.len()
        );
        Ok(meta)
    }

    fn open_stream(
        &self,
        meta: &TorrentMeta,
        file: &TorrentFile,
    ) -> Result<Box<dyn ByteSource>, MagnetError> {
        if self.port == 0 {
            return Err(MagnetError::Backend("invalid rqbit port"));
        }
        let url = format!(
            "http://127.0.0.1:{}/torrents/{}/stream/{}",
            self.port, meta.id, file.index
        );
        let source = HttpRangeSource::open(url)?;
        log::info!(
            "nova-magnet: streaming file {} from {}",
            file.index,
            source.label()
        );
        Ok(Box::new(source))
    }
}

fn parse_meta(json: &Value) -> Result<TorrentMeta, MagnetError> {
    let id = json["id"]
        .as_u64()
        .or_else(|| json["details"]["id"].as_u64())
        .ok_or(MagnetError::Backend("torrent has no id"))?;
    let details = if json["details"]["files"].is_array() {
        &json["details"]
    } else {
        json
    };
    let raw_name = details["name"]
        .as_str()
        .or_else(|| json["name"].as_str())
        .unwrap_or("Magnet stream");
    let files = details["files"]
        .as_array()
        .ok_or(MagnetError::Backend("torrent has no files"))?
        .iter()
        .enumerate()
        .filter(|(_, file)| file["included"].as_bool().unwrap_or(true))
        .filter_map(|(index, file)| {
            let name = file["name"].as_str()?;
            if name.is_empty() {
                return None;
            }
            Some(TorrentFile {
                index,
                name: name.to_owned(),
                size: file["length"].as_u64().unwrap_or(0),
            })
        })
        .collect::<Vec<_>>();
    if files.is_empty() {
        return Err(MagnetError::Backend("torrent has no files"));
    }
    Ok(TorrentMeta {
        id,
        title: raw_name.to_owned(),
        files,
    })
}

fn request(
    port: u16,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
) -> Result<Vec<u8>, MagnetError> {
    if port == 0 {
        return Err(MagnetError::Backend("invalid rqbit port"));
    }
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
        .map_err(|_| MagnetError::Backend("rqbit is unreachable"))?;
    stream
        .set_read_timeout(Some(REQUEST_TIMEOUT))
        .map_err(|_| MagnetError::Backend("rqbit read timeout"))?;
    stream
        .set_write_timeout(Some(REQUEST_TIMEOUT))
        .map_err(|_| MagnetError::Backend("rqbit write timeout"))?;
    let body = body.unwrap_or_default();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .map_err(|_| MagnetError::Backend("rqbit request failed"))?;
    stream
        .write_all(body)
        .map_err(|_| MagnetError::Backend("rqbit request failed"))?;
    let mut response = Vec::new();
    stream
        .take((MAX_RESPONSE_BYTES + 1) as u64)
        .read_to_end(&mut response)
        .map_err(|_| MagnetError::Backend("rqbit response failed"))?;
    if response.len() > MAX_RESPONSE_BYTES {
        return Err(MagnetError::Backend("rqbit response too large"));
    }
    parse_response(&response)
}

fn parse_response(response: &[u8]) -> Result<Vec<u8>, MagnetError> {
    let split = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or(MagnetError::Backend("malformed rqbit response"))?;
    let head = String::from_utf8_lossy(&response[..split]);
    let mut lines = head.lines();
    let status = lines.next().unwrap_or_default();
    let mut status_parts = status.split_whitespace();
    let proto = status_parts.next().unwrap_or_default();
    let code: u16 = status_parts
        .next()
        .and_then(|token| token.parse().ok())
        .unwrap_or(0);
    if !proto.starts_with("HTTP/1.") || !(200..300).contains(&code) {
        return Err(MagnetError::Backend("rqbit returned an error status"));
    }
    let chunked = lines.any(|line| {
        line.split_once(':').is_some_and(|(name, value)| {
            name.trim().eq_ignore_ascii_case("transfer-encoding")
                && value.to_ascii_lowercase().contains("chunked")
        })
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
            .position(|window| window == b"\r\n")
            .ok_or(MagnetError::Backend("malformed rqbit chunk"))?;
        let size_text = String::from_utf8_lossy(&rest[..line_end]);
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| MagnetError::Backend("malformed rqbit chunk"))?;
        rest = &rest[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        let chunk_total = size
            .checked_add(2)
            .ok_or(MagnetError::Backend("malformed rqbit chunk"))?;
        if rest.len() < chunk_total || &rest[size..chunk_total] != b"\r\n" {
            return Err(MagnetError::Backend("truncated rqbit chunk"));
        }
        if out.len().saturating_add(size) > MAX_RESPONSE_BYTES {
            return Err(MagnetError::Backend("rqbit response too large"));
        }
        out.extend_from_slice(&rest[..size]);
        rest = &rest[chunk_total..];
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_meta, parse_response, RqbitBackend, TorrentBackend};
    use crate::MagnetLink;
    use serde_json::Value;

    #[test]
    fn parses_included_files_with_rqbit_indices() {
        std::env::set_var("NOVA_MUTE", "1");
        let json: Value = serde_json::from_str(
            r#"{"id":7,"details":{"name":"Feature.mkv","files":[
                {"name":"sample.mkv","length":10,"included":false},
                {"name":"feature.mp4","length":900,"included":true},
                {"name":"extras.mp4","length":5000,"included":false}
            ]}}"#,
        )
        .unwrap();
        let meta = parse_meta(&json).unwrap();
        assert_eq!(meta.id, 7);
        assert_eq!(meta.title, "Feature.mkv");
        assert_eq!(
            meta.files
                .iter()
                .map(|file| (file.index, file.name.as_str(), file.size))
                .collect::<Vec<_>>(),
            vec![(1, "feature.mp4", 900)]
        );
    }

    #[test]
    fn parses_fixed_and_chunked_loopback_responses_and_rejects_malformed() {
        std::env::set_var("NOVA_MUTE", "1");
        let fixed = b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabc";
        assert_eq!(parse_response(fixed).unwrap(), b"abc");
        let created = b"HTTP/1.1 201 Created\r\nContent-Length: 2\r\n\r\nok";
        assert_eq!(parse_response(created).unwrap(), b"ok");
        let chunked =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3;ext=1\r\nabc\r\n0\r\n\r\n";
        assert_eq!(parse_response(chunked).unwrap(), b"abc");
        let error = b"HTTP/1.1 500 200 Internal Error\r\nContent-Length: 0\r\n\r\n";
        assert!(parse_response(error).is_err());
        let overflow =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\nabc\r\n";
        assert!(parse_response(overflow).is_err());
        let bad_crlf = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabcXX0\r\n\r\n";
        assert!(parse_response(bad_crlf).is_err());

        let magnet: MagnetLink = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567"
            .parse()
            .unwrap();
        assert!(RqbitBackend::new(0).resolve(&magnet).is_err());
    }
}

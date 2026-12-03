# nova-source

Seekable, bounded-memory byte sources for the new Nova demuxer.

This crate sits below demuxing. It answers one question: *give me bytes
`[offset, offset + len)` and tell me how long the resource is.* It does not
demux, decode, download whole files, or call yt-dlp, mpv, FFmpeg, or any C
codec.

## Boundary

| Source | Use |
| --- | --- |
| `FileSource` | A local file, read with positioned reads from one shared handle. No whole-file buffering or mmap. |
| `HttpRangeSource` | An HTTP(S) resource that supports `Range`. `HEAD`/first-range probe for length, then one ranged `GET` per read. |
| `GrowingFileSource` | An append-only file being written by rqbit or another downloader. Reads wait for the range, with a timeout. |

All three implement `ByteSource`:

```rust
pub trait ByteSource: Send + Sync {
    fn len(&self) -> Option<u64>;
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, SourceError>;
    fn is_empty(&self) -> Option<bool>;
    fn is_finalized(&self) -> bool;
    fn cancel(&self);
}
```

`SeekableSourceReader` turns any `ByteSource` into `Read + Seek` and implements
Symphonia's `MediaSource` directly:

```rust
use nova_source::{FileSource, SeekableSourceReader};
use std::sync::Arc;

let source = FileSource::open("video.mkv")?;
let reader = SeekableSourceReader::new(Arc::new(source));
let stream = symphonia_core::io::MediaSourceStream::new(
    Box::new(reader),
    Default::default(),
);
```

## HTTP behavior

- Length probe: `HEAD`; if `HEAD` is unsupported, forbidden, not found, or has
  no length, `GET` with `Range: bytes=0-0`. A `416` with
  `Content-Range: bytes */N` also learns `N`.
- Reads send an explicit `Range`. A `206` is accepted only when
  `Content-Range` starts at the requested offset, does not exceed the requested
  span, and agrees with `Content-Length` and any known total.
- `416` returns EOF only when the requested offset is at or past the known (or
  just-learned) length.
- `200` is usable at offset zero. A server that ignores `Range` at a nonzero
  offset returns `SourceError::RangeIgnored`; the crate does not download the
  prefix to fake a seek.
- Redirects are followed manually with ureq's own redirect following disabled.
  Every hop must satisfy the policy:
  - scheme must be `http` or `https`;
  - `https` to `http` downgrades are rejected;
  - targets with embedded userinfo are rejected;
  - targets with raw control characters or whitespace are rejected;
  - at most **5** redirects are followed.
  A loop returns `SourceError::RedirectLimit`; a policy violation returns
  `SourceError::RedirectRejected`.
- Unknown length stays `None`; reads are allowed and EOF is discovered from the
  response. `len()` must not be assumed to be zero when it is `None`.
- `cancel()` flags the source and shuts down the shared `ureq` agent, which
  interrupts an in-flight socket read. The source is not reusable afterwards.

HTTP/TLS is `ureq` 3.5.2 with its `rustls` feature (default rustls provider and
`webpki-roots`). Checked against the ureq 3.5.2 docs on 2026-12-03.

Initial URLs and redirect targets are validated by this crate before ureq sees
them: raw control characters/whitespace, empty hosts, and embedded userinfo are
rejected explicitly rather than left to the client parser.

## Limits

Every buffer has a cap; no arithmetic on offsets is unchecked.

| Limit | Value |
| --- | --- |
| One `read_at` buffer | 8 MiB (`MAX_READ`) |
| Growing-file cache | 32 MiB (`MAX_GROWING_CACHE_BYTES`) |
| Growing-file cache entries | 1024 (`MAX_GROWING_CACHE_ENTRIES`) |
| HTTP redirects | 5 (`HTTP_MAX_REDIRECTS`) |
| HTTP response headers | 16 KiB |
| HTTP idle connections | 2 total, 1 per host |
| HTTP default timeout | 30 s global/body, 5 s connect |
| Growing default wait | 30 s per read, 10 ms poll |

`GrowingConfig` and `HttpConfig` allow smaller values; values above the hard
caps are clamped. The growing cache stores exact spans, so overlapping small
reads can waste space but can never exceed the byte or entry cap.

The growing source checks the path's metadata and file identity before each
read. A length decrease, an identity change, or a same-length rewrite detected
via modified time clears the cache and advances a generation counter; a read
that straddles the change returns `SourceError::FileChanged`. Identity uses
`same-file` (file index/volume on Windows, device/inode on Unix), so a replace
that preserves timestamps and length is still detected. A single extra
read-only identity handle is held per source.

## Security notes

- `redact_url` reduces a URL to `scheme://host`. Userinfo, port, path, query,
  and fragment never appear. `redact_path` returns `"<local-file>"`.
- This crate logs only the redacted label and HTTP status. It never logs
  headers, query strings, file names, magnet links, or credentials.
- Errors carry a status code or a static transport category; they never carry
  the URL or a response body.
- Initial URLs and redirect targets are checked for scheme, userinfo, and raw
  control/whitespace before being handed to ureq. Only `http` and `https` are
  accepted.
- `ureq`'s own `DEBUG` logging may include the request URI. Keep the `ureq`
  target at `INFO` or below in applications that handle private URLs; this crate
  cannot change a dependency's log output.
- Range and content-length validation prevents a server from making a small
  read consume an unbounded body. A `200` at a nonzero offset is rejected.
- TLS uses rustls; tests use plain HTTP on `127.0.0.1` and never touch the
  public internet.

## What is not covered

- No reconnects or retries; a transient HTTP failure surfaces as an error.
- No multi-connection parallel range fetches. Reads are synchronous.
- No ETag/Last-Modified revalidation. If a remote resource changes length, the
  source reports `LengthMismatch` rather than mixing representations.
- No TLS integration test (the unit/integration suite is local plain HTTP).
- No demuxer, decoder, subtitle, audio, or playback integration.

## Verification

```text
cargo fmt --all -- --check
cargo test -p nova-source
cargo clippy -p nova-source --all-targets -- -D warnings
cargo check --all-targets
cargo run -p nova-source --bin source_probe -- <file-or-url> [offset] [length]
```

The test server is a local `TcpListener`; tests cover normal ranges, redirect
chains, redirect loops, downgrade/unsupported-scheme/userinfo/control-character
redirect rejection, 403/404 `HEAD` fallback, 416, short bodies, oversized
`Content-Length`, timeout, cancellation, 200 handling, file reads, growing-file
waits, bounded cache, truncate/replace cache invalidation, and Symphonia
`MediaSourceStream`.

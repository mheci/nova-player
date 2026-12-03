# nova-url-playback

Pure-Rust HTTP/URL playback. `UrlPlayback` connects `nova-source` HTTP range
reads to the `nova-media` container demuxer and decoders. It does not start
FFmpeg, mpv or any external process.

```rust
use nova_url_playback::{HttpConfig, UrlPlayback};

let mut playback = UrlPlayback::open("https://example.com/video.mp4")?;
let duration = playback.duration_seconds();
let seek = playback.seek(30.0)?;
while let Some(output) = playback.next_output()? {
    // MediaOutput::Video(VideoFrame) / MediaOutput::Audio(AudioBlock)
}
# Ok::<(), Box<dyn std::error::Error>>(())
```

Use `open_with_config` to set `HttpConfig::timeout`, `connect_timeout` and
`max_read`. `UrlPlayback::stats()` reports decoded frames/blocks plus decode
and seek error counts; `UrlPlayback::cancel()` aborts in-flight range reads.

Limits:

- Container formats come from Symphonia (`mp4`/`mov`, `mkv`/`webm`, `ogg`,
  `flac`, `wav`); video is H.264/HEVC and audio is AAC on the Rust decode path.
- The server must honour HTTP range requests with `206 Partial Content`.
  Servers that return `200 OK` only work at offset zero and fail on seek.
- Redirects are limited to five validated `http`/`https` hops. There is no
  cookie jar, custom header, userinfo credential or proxy support; resolved
  CDN URLs that need those must be opened with an authenticated source first.
- HLS/DASH manifests are not parsed here; a direct media URL is required.

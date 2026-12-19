# nova-url-playback

Pure-Rust HTTP/URL playback. `UrlPlayback` connects `nova-source` HTTP range
reads to the `nova-media` container demuxer and decoders. It does not start
FFmpeg, mpv or any external process.

```rust
use nova_url_playback::{HttpConfig, UrlPlayback};

let mut playback = UrlPlayback::open("https://example.com/video.mp4")?;
let cancel = playback.cancel_handle();
let duration = playback.duration_seconds();
let seek = playback.seek(30.0)?;
while let Some(output) = playback.next_output()? {
    // MediaOutput::Video(VideoFrame) / MediaOutput::Audio(AudioBlock)
}
drop(cancel);
# Ok::<(), Box<dyn std::error::Error>>(())
```

Use `open_with_config` (or `open_public` / `open_public_with_config` to block
all private/loopback IP destinations) to set `HttpConfig::timeout`,
`connect_timeout` and `max_read`. `UrlPlayback::stats()` reports delivered
frames/blocks, seek preroll frames discarded, and separate decode, source and
seek error counts; `UrlPlayback::cancel_handle()` produces a `Clone + Send + Sync`
`UrlCancelHandle` that can interrupt blocked range reads from another thread.

Limits & guarantees:

- Container formats come from Symphonia (`mp4`/`mov`, `mkv`/`webm`, `ogg`,
  `flac`, `wav`); video is H.264/HEVC (capped at 8K DCI, `8192x4320`, before
  frame allocation) and audio is AAC/PCM/FLAC/MP3/Vorbis on the Rust decode path.
- Container probe hints are derived from the final post-redirect effective URL.
- Strong `ETag` and `Last-Modified` validators are pinned across range requests
  so mid-playback representation changes fail cleanly with `SourceError::FileChanged`.
- Large demux reads are automatically split into chunks of at most `max_read`.
- Failed seeks preserve the prior playback state and buffered outputs.
- Redirects are limited to five validated `http`/`https` hops (no HTTPS->HTTP
  downgrade, no userinfo, no public-to-private cross-zone redirect, and HTTP
  domain IPs are pinned per request to prevent DNS rebinding).
- HLS/DASH manifests are not parsed here; a direct media URL is required.

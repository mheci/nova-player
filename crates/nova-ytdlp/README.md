# nova-ytdlp

yt-dlp provider bridge for Nova's pure-Rust URL playback.

This crate sits between a page URL and the URL playback layer. It invokes the
external `yt-dlp` executable with `--dump-single-json`, validates the JSON,
selects a direct HTTP(S) format, and returns the media URL, request headers,
duration and tracks. It does not download media, demux, decode, mux, or call
FFmpeg/mpv.

## Boundary

| Layer | Responsibility |
| --- | --- |
| `nova-ytdlp` | Find/invoke yt-dlp, validate metadata, select a format, redact logs. |
| `nova-url-playback` (player side) | Open the returned HTTP(S) URL(s), apply headers, seek, feed the demuxer. |
| `nova-source` | Positioned byte reads. `HttpRangeSource` currently takes only a URL; per-request headers must be added by the playback layer before yt-dlp tracks with non-empty headers can use it. |
| `yt-dlp` | Site extraction, cookies, signatures and format discovery. |

The hand-off is intentionally small:

```rust
pub struct Track {
    // metadata...
    pub fn url(&self) -> &StreamUrl;     // direct http(s) URL
    pub fn headers(&self) -> &Headers;   // request headers, values never logged
}
```

A progressive format is one `TrackKind::Video` track whose `audio_codec` is
`Some`. Separate DASH-style formats produce a video track and an audio track;
the playback layer must open both. `ResolvedStream::has_audio` covers both
cases.

## Usage

```rust
use nova_ytdlp::{select_stream, CancelToken, FormatSelection, Ytdlp, YtdlpOptions};

# fn main() -> Result<(), Box<dyn std::error::Error>> {
let client = Ytdlp::discover(YtdlpOptions::default())?;
let cancel = CancelToken::new();
let info = client.probe("https://example.com/video", &cancel)?;

// Reuse the probe result for the quality UI; no second yt-dlp invocation.
let stream = select_stream(&info, FormatSelection::MaxHeight(1080))?;
for track in &stream.tracks {
    // Hand these to the URL playback layer. Do not log the URL.
    let _url = track.url().as_str();
    let _headers = track.headers().iter();
}
# Ok(())
# }
```

`Ytdlp::resolve(url, selection, cancel)` is the one-call form. Blocking calls
must run on a worker thread.

## Format selection

| Selection | Behavior |
| --- | --- |
| `Best` | Highest video; adds the best audio track when the video is not muxed. Falls back to audio if the video has no video formats. |
| `MaxHeight(h)` | Same, but only video formats with a known height at or below `h`. Unknown-height formats are excluded. |
| `AudioOnly` | Best format with audio and no video. Returns `NoAudioFormat` when only muxed formats exist. |
| `Format(id)` | Exact format ID from a probe. The format must be playable and must already carry audio. |

Ranking uses height, fps, muxed-before-split at equal height, bitrate, size and
format ID. yt-dlp's `tbr`/`vbr`/`abr` values are exposed as kbps without unit
conversion.

Formats are excluded when any of these is true:

- the URL is not plain `http`/`https` (`m3u8`, DASH, RTMP, manifest URLs);
- `request_data` (POST), `fragments`, `fragment_base_url`, or `is_dash_periods`;
- DRM (`has_drm` true or `"maybe"`), storyboards, unavailable/broken formats;
- no video or audio codec.

Only the direct HTTP formats a ranged GET player can open are selected. HLS,
DASH and fragmented formats are reported as `NoPlayableFormats`; they are a
remaining provider gap, not silently concatenated.

## Cookies, headers and proxy

`YtdlpOptions` supports:

- `CookieSource::File(path)` → `--cookies PATH` (plus Netscape cookie-jar domain/path/`Secure`/expiry scoping onto returned media `Track::headers()`);
- `CookieSource::Browser("firefox")` → `--cookies-from-browser=firefox`;
- `ProxyUrl` → `--proxy=...`, including `socks5`;
- request `Headers` → `--add-header=Name: value` for yt-dlp extraction, plus origin-scoped propagation into `Track::headers()` (credential-bearing headers are only attached to tracks matching the page host without HTTPS→HTTP downgrade);
- `extractor_args` → `--extractor-args=IE_KEY:ARGS` (leading/trailing whitespace rejected);
- `socket_timeout` (preserving fractional seconds) and an overall `timeout`.

Browser identifiers are restricted to a plain token; profiles/keyring selectors
are not accepted so the value cannot become a path. Cookie files must already
exist.

Metadata probes write options and the target URL into a permission-restricted
temporary config file passed via `--ignore-config --config-locations TEMP_CFG`,
keeping proxy credentials, header values, and signed URLs out of OS process
listings (`argv`).

## Security and redaction

- `StreamUrl` and `ProxyUrl` have redacting `Debug` implementations. The only
  way to get the full value is `as_str()`, documented "do not log".
- `Headers` `Debug` prints names only, never values. This covers `Cookie`,
  `Authorization`, PO tokens and signed headers.
- `CookieSource::File` prints `<redacted>`; proxy userinfo is stripped.
- `YtdlpError` never stores a URL or header value. Non-zero exits keep at most
  six redacted stderr lines (2 KiB), with every URL-like token reduced to
  `scheme://host/…` and control characters removed.
- Only `http`/`https` page and media URLs are accepted. Userinfo, raw
  whitespace/control characters and backslashes are rejected.
- Header names/values, counts, lengths and total bytes are validated; CR/LF
  injection cannot reach the child.
- No shell is used: argv is passed directly. On Windows the child gets
  `CREATE_NO_WINDOW`; stdin is null.
- `stdin` is null and stdout/stderr are bounded and drained on cancellation or
  timeout.
- The crate does not log. If a caller logs an error, the error is already
  redacted.

## Limits

| Limit | Value |
| --- | --- |
| Metadata JSON | 8 MiB (`METADATA_OUTPUT_LIMIT`) |
| Version output | 4 KiB |
| stderr diagnostic tail | 64 KiB |
| Error detail | 2 KiB, 6 lines |
| Page/media URL | 16 KiB (`MAX_URL_LEN`) |
| Proxy URL | 4 KiB (`MAX_PROXY_URL_LEN`) |
| HTTP headers | 32 names, 128-byte names, 4 KiB values, 64 KiB total |
| Extractor arguments | 8 values, 4 KiB each |
| Overall timeout | 1 ms–600 s; default 60 s (`DEFAULT_TIMEOUT`) |
| Cancellation poll | 10 ms |

## Tests

Unit tests cover URL/header validation, redaction, JSON parsing (playlists,
upcoming/private videos, DRM, HLS, POST/fragmented formats), selection (best,
height cap, audio-only, exact IDs) and argv construction.

Integration tests run a mock `mock_ytdlp` binary built from this crate. A test
URL such as `https://fixture.test/basic?run=<pid>` selects `tests/fixtures/*.json`;
the mock records its argv so tests assert cookie/proxy/header flags, redacted
stderr, timeout and cancellation. No public network is used.

```text
cargo fmt --all -- --check
cargo test -p nova-ytdlp
cargo clippy -p nova-ytdlp --all-targets -- -D warnings
cargo check --locked --all-targets
```

yt-dlp CLI options (`--dump-single-json`, `--cookies`, `--cookies-from-browser`,
`--add-header`, `--ignore-config`, `--no-playlist`, `--socket-timeout`,
`--extractor-args`, `--proxy`, `--no-warnings`, `--no-progress`) were checked
against the yt-dlp master README on **2026-12-03**.

## Not covered

- HLS/DASH/fragmented playback, muxing separate tracks, and subtitle tracks.
- Playlists, channels, live chat, or multi-video results (rejected explicitly).
- Seeking live streams; `is_live` is reported but live policy is the player's.
- Cookie import decryption, browser-profile/keyring selection, and login flows.
- Automatic yt-dlp updates or extractor rotation beyond what the installed
  yt-dlp provides.
- A second yt-dlp call to refresh expired media URLs; probe again if a URL is
  no longer accepted by the CDN.
- Header injection into `nova-source::HttpRangeSource`; that crate currently
  accepts only a URL, so tracks with non-empty headers need the playback layer
  to add request-header support.
- Process-tree cleanup. Timeout and cancellation terminate the direct yt-dlp
  child; a JavaScript runtime that yt-dlp itself spawned may outlive it briefly.
- `FormatSelection::Format` for a video-only exact format. Use `Best`/`MaxHeight`
  so the bridge pairs audio; an exact video-only choice returns
  `FormatHasNoAudio`.

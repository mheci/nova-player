# YouTube and yt-dlp support

This document covers the optional yt-dlp core in `src/ytdlp.rs`, the in-app
`UrlUi` dialog, and their wiring into `app.rs`, `playback.rs`, `mpv.rs`, and
`settings.rs`. The core does not open windows, start playback, or run work on the
UI thread. yt-dlp is optional: local-file playback works without it.

## User setup

Install yt-dlp for the current user:

```powershell
winget install yt-dlp
```

Close and reopen Nova Player after installation so it inherits the updated
`PATH`. Verify the installation in a terminal:

```powershell
yt-dlp --version
```

The Windows Setup can install yt-dlp under `tools\` next to Nova. At startup,
Nova prepends that folder to its own process `PATH`; it does not change the
system or user PATH. Portable and source runs can still use an external install.

Nova searches for `yt-dlp.exe` in this order:

1. `NOVA_YTDLP` (a path only, not a command line).
2. The directory containing `nova-player.exe`.
3. `tools\yt-dlp.exe` next to `nova-player.exe`.
4. Every executable directory on `PATH`, including the prepended `tools\` folder.
5. `%LOCALAPPDATA%\Programs\yt-dlp\yt-dlp.exe`.
6. `%APPDATA%\yt-dlp\yt-dlp.exe`.
7. `yt-dlp\yt-dlp.exe` under `%ProgramFiles%`,
   `%ProgramFiles(x86)%`, and `%ProgramW6432%`.

Settings → Backend has **yt-dlp.exe** (empty = auto-discovery) and
**Cookies from** (empty = off, otherwise a browser identifier such as `firefox`).
Invalid browser identifiers are rejected when settings are saved. A missing
binary returns an error containing the winget command, `NOVA_YTDLP`, and the
Settings fix; it never silently falls back to another site-specific downloader.
`.bat` and `.cmd` overrides are rejected because the runner does not use a shell.

## Supported input

Only one `http://` or `https://` media-page or direct-media URL is accepted.
Leading and trailing whitespace is ignored. Local paths, `file://`, other
schemes, embedded whitespace/control characters, credentials in the authority,
and shell-like input are rejected.

Playlist expansion is deliberately disabled with `--no-playlist`. A playlist
URL therefore does not become multiple Nova playlist entries in this pass.
Ordinary local-file playback is unchanged.

## Mandatory per-URL quality prompt

Every newly opened URL must show a quality modal before playback starts. The
persisted `YtdlpConfig.quality` is only the preselected default in that modal;
it must never suppress the prompt.

The modal is populated from the link's actual yt-dlp metadata:

- `Best available`, when the selected backend has at least one usable format.
- One choice per distinct, valid video height, sorted highest first. Labels use
  the real height, optionally with dimensions and container, for example
  `1080p (1920x1080, mp4)`.
- `Audio only`, only when an audio-only or audio-capable format exists.

There is no fixed 720p/1080p/1440p/2160p fallback list. Missing, zero, negative,
non-numeric, or implausibly large heights do not create a resolution choice.
If metadata cannot be read, or the selected backend has no usable formats, the
core returns an error and the UI must show Retry/Refresh (and Cancel), not an
empty or invented prompt.

The prompt worker can return title, duration in seconds (`f64`), uploader, and
live status through `QualityPrompt`. Missing display fields are tolerated.
Titles are trimmed, control/bidi characters are removed, whitespace is
collapsed, and titles are bounded to 512 characters.

### Format filtering

`parse_metadata` reads `formats`, `requested_formats`, and `required_formats`
(plus a usable top-level format) into `YtFormat` entries with format ID, URL,
height, width, codecs, extension, protocol, size, HTTP headers, and audio/video
flags. Duplicate format IDs are removed.

Entries are ignored when they are storyboards/images, DRM-marked, explicitly
broken or fragmented-broken, unavailable, lack a usable HTTP(S) URL/protocol,
have no recognized audio or video codec, or have an unsafe format ID. Codec
values equal to `none` are handled case-insensitively.

### Backend-specific choices

| Backend | Heights shown | Exact selector sent during playback |
| --- | --- | --- |
| mpv | Every usable video height, including video-only DASH formats | Video format ID, or `video_id+audio_id` when audio is separate |
| Native/FFmpeg | Only heights with one usable audio+video URL; DASH video-only heights are excluded | One progressive format ID |
| Either, Audio only | Best audio-only format preferred; an audio-capable combined format is a fallback | Audio/combined format ID |

For the same height, Nova chooses the actual format with the best available
height/tbr/fps/size ranking (then format ID for deterministic ties). For mpv,
the best audio-only format is paired with a video-only format. A combined
audio+video format does not get a redundant `+audio` selector.

Native choices never contain `+`. If `yt-dlp -g` nevertheless returns multiple
URLs, resolution fails with a clear mpv/single-format error; Nova never
concatenates video and audio URLs.

`BackendKind::Auto` must be resolved to `Native` or `Mpv` before calling
`available_qualities` or `prepare_url_prompt`.

## Selectors

The prompt uses exact format IDs from `QualityChoice`, not the compatibility
filters below. Compatibility builders remain available for diagnostics or
callers that do not have metadata:

| Quality | `Quality::native_selector()` | `Quality::mpv_selector()` |
| --- | --- | --- |
| Best | `best[acodec!=none][vcodec!=none]/best` | `bv*+ba/b` |
| Height H (1080, 720, 1440, etc.) | `best[height<=H][acodec!=none][vcodec!=none]` | `bv*[height<=H]+ba/b[height<=H]` |
| Audio only | `bestaudio` | `ba` |

There is no silent quality fallback after a prompt selection. If the exact
format ID disappears or becomes unavailable between metadata discovery and
resolution, yt-dlp returns an error. The UI should refresh metadata and prompt
again; it must not quietly substitute a different resolution.

## mpv versus native playback

### mpv

`mpv_args(config, choice)` returns argument-array entries including:

- `--ytdl=yes`
- `--ytdl-format=<exact format selector>`
- `--script-opts=ytdl_hook-ytdl_path=<resolved yt-dlp.exe>`
- `--ytdl-raw-options-append=no-playlist=`
- Optional cookies and sanitized extra yt-dlp options
- `--vid=no` for an Audio-only choice

mpv/yt-dlp performs any required download and audio/video merge. Video-only
DASH heights are valid prompt choices for this backend. Append these arguments
after user mpv options and before the existing `--` URL separator so user
settings cannot override Nova's exact selection.

For a UI that already owns executable/path setup, `mpv_playback_args(choice)`
returns only the exact `--ytdl-format=<selector>` and, for Audio only,
`--vid=no`. It never includes a URL or path. `choice.is_audio_only()` exposes
the same boolean to the UI. These playback arguments must also come after user
options and before `--`; the caller adds `--ytdl=yes`, script/path options, and
the URL separately.

### Native/FFmpeg

`resolve_stream(url, choice, config)` runs `yt-dlp -g -f <exact-id>` and returns
one `ResolvedStream` with:

- `url` and sanitized `http_headers` for the exact selected format;
- `audio_only`, `title`, and `duration` (`Option<f64>` seconds);
- `format_id`, `height`, and a display-ready `resolution` such as `1080p` or
  `Audio only`.

Top-level metadata headers are inherited by every format. Per-format headers
override top-level names case-insensitively, so a format-specific `User-Agent`,
`Referer`, or `Cookie` wins. Header names must be HTTP tokens; values cannot
contain control characters (including CR/LF/NUL). Nova caps headers at 32
entries, 128 bytes per name, 4096 bytes per value, and 64 KiB total. Invalid
headers fail metadata parsing without echoing header values. `Debug` output for
metadata, choices, and resolved streams redacts headers to a count.

If yt-dlp provides no headers, `http_headers` remains `None`; `yt-dlp -g` itself
does not print headers. The native backend must apply any returned headers to
its FFmpeg input. Sites that require headers can fail if the UI/backend drops
them; mpv remains the recommended fallback.

For Audio only, the UI must set the native engine to audio enabled and video
disabled. For mpv, use the generated `--vid=no` argument and hide/ignore the
video surface. Do not merely select an audio track while leaving video active.

## Cookies and extra arguments

These are opt-in persisted fields, never inferred from the URL:

- `cookies_from_browser`: a browser identifier such as `chrome`, `firefox`, or
  `edge`. Paths, profiles with spaces, separators, control characters, and
  values over 64 bytes are rejected. The browser may need to be closed, and
  browser cookie encryption/version changes can prevent access.
- `extra_args`: at most 16 entries, each at most 512 bytes. Each entry must be
  one long option (`--name` or `--name=value`); positional arguments, `--`,
  controls/NUL/newlines, and surrounding whitespace are rejected. Use
  `--name=value` when an option has a value. These are advanced, trusted
  settings and can change yt-dlp's network behavior.

The process runner uses `Command::new` plus argument arrays only. Fixed mode,
format, and no-playlist options are placed after extra arguments for metadata
and native resolution. mpv forwarding rejects `format` overrides and appends
`no-playlist` last. mpv's list-option syntax cannot safely represent every
comma/bracket/semicolon case, so those values are rejected with an actionable
error rather than guessed.

Only play content you own or are authorized to access, and respect the site's
terms and applicable copyright law. Nova does not bypass DRM; DRM-marked
formats are excluded and DRM playback is never supported.

## Execution limits and cancellation

- Metadata: 60-second deadline, at most 8 MiB of captured stdout.
- Native stream resolution: 30-second deadline, at most 1 MiB of stdout.
- stderr: continuously drained, with only the last 64 KiB retained for a short
  diagnostic. Output beyond a cap is still drained but marked truncated.
- Timeout and cancellation kill and reap the yt-dlp child. No shell is used.
- `CancelToken` is clonable. Cancellation is checked before spawn, during the
  wait loop, and before returning a result.

All metadata and resolution calls are blocking. Call them on a worker thread.

## Privacy

Opening a URL sends that URL to the local yt-dlp process and then to the site
and media hosts selected by yt-dlp. Metadata includes title, uploader, duration,
and format information. If enabled, yt-dlp reads cookies from the chosen local
browser; those cookies may be sent to the relevant site. Native playback sends
the resolved media URL to FFmpeg, while mpv resolves it through yt-dlp.
Returned HTTP headers, including any Cookie header selected by yt-dlp, are sent
to the media host by FFmpeg when the backend applies them.

This module adds no telemetry. Error text can include site diagnostics and
URLs supplied by yt-dlp, so review logs before sharing them. Persisted resume
keys or history containing full URLs should be treated as browsing history.

## Limitations

- Single media URL only; no playlist expansion or playlist import.
- Login, age, geo, subscription, and site-restriction failures depend on
  yt-dlp and the user's authorized access.
- Live streams expose `is_live`; duration/seek behavior and native progressive
  availability vary by site. A live stream may fail after the prompt if its
  exact format changes.
- Native playback cannot merge DASH audio/video. The UI/backend must forward
  `ResolvedStream.http_headers` to FFmpeg; that engine wiring is not part of
  this core module.
- DRM is never supported.
- Cancellation covers metadata/resolution subprocesses, not an mpv process
  that has already started playback.

## Core API

- `is_supported_url`, `normalize_url`
- `find_ytdlp`, `YtdlpConfig::{validate, resolve_executable}`
- `parse_metadata`, `YtInfo`, `YtFormat`, `sanitize_title`
- `available_qualities(&YtInfo, BackendKind) -> Result<Vec<QualityChoice>, String>`
- `prepare_url_prompt(url, config, backend, cancel) -> Result<QualityPrompt, String>`
- `fetch_metadata[_cancellable]`
- `resolve_stream[_cancellable](url, choice, config)`
- `parse_resolved_stream(output, choice)`
- `mpv_playback_args(choice)`, `mpv_args(config, choice)`
- `Quality`, `QualityChoice`, `CancelToken`, `ResolvedStream`

## In-app UI behavior (implemented)

- **Open:** Media ▸ Open URL… or `Ctrl+U` opens the `UrlUi` modal. One `http(s)`
  URL is also accepted as a command-line argument; local paths still go through
  the normal playlist. No URL appears in the local file dialog filter.
- **Config each frame:** `App` resolves `Auto` through `playback::resolve_backend`
  and feeds `UrlUi` the effective backend, yt-dlp path, cookies browser, and
  `last_stream_height`. The height only preselects a row; the modal is mandatory
  for every newly opened URL.
- **Metadata:** the worker calls `prepare_url_prompt`; the modal shows actual
  title/uploader/duration and only backend-compatible choices from the link.
  Errors offer Retry/Cancel, never an invented resolution list. `Esc`/Cancel
  cancels the worker token.
- **Confirm:** native resolves the exact format with `yt-dlp -g -f` and forwards
  sanitized headers to FFmpeg; audio-only disables video. mpv receives the URL
  plus `--ytdl=yes`, `--script-opts=ytdl_hook-ytdl_path=…`, cookies/no-playlist
  raw options, and the exact `--ytdl-format=…` (and `--vid=no` for audio only),
  appended **after** user mpv options and before `--`.
- **State:** URL playback skips resume positions and local sidecar subtitles;
  the title and duration come from the prompt until backend properties arrive.
  The selected height is persisted for the next prompt's preselection only.
  A startup failure shows the existing error bar; its Retry restarts the URL
  flow. Closing the app cancels any pending URL work.

## Exact UI/backend integration checklist (historical design notes)

1. **Settings (`src/settings.rs`)**: add `pub ytdlp: YtdlpConfig` (or equivalent
   persisted fields), default it, expose enabled/path/quality/cookies/extra
   args, and call `YtdlpConfig::validate`. Quality is a preselected default,
   not a prompt bypass.
2. **URL entry (`src/app.rs`)**: detect pasted/dropped URLs with
   `is_supported_url` before local `Path::is_file` checks. Keep remote items
   distinct from `player::Playlist`'s local `PathBuf` entries. Resolve
   `BackendKind::Auto` first.
3. **Metadata worker**: clone the URL/config/backend, create a `CancelToken`,
   and call `prepare_url_prompt` on a worker. Use a request generation ID and
   discard stale results. Do not call `Playback::open` yet.
4. **Modal**: show title/duration/uploader/live state and only
   `QualityPrompt.choices`. Preselect the first choice matching
   `YtdlpConfig.quality`; if absent, preselect Best. Show the modal for every
   new URL. On metadata/format error, show Retry/Refresh and Cancel instead of
   a quality list.
5. **Cancel**: call `CancelToken::cancel`, clear the pending request, and do
   not load. Re-check the token and request ID before starting playback so a
   late worker result cannot reopen a cancelled URL.
6. **Selection**: remember `choice.quality` only as the next prompt's default.
   Start a second worker for native resolution; mpv argument construction is
   local but playback startup must also remain off the UI thread.
7. **Native (`src/playback.rs`, `src/engine.rs`)**: call
   `resolve_stream_cancellable` with the selected `QualityChoice`. Apply
   `ResolvedStream.http_headers` to the FFmpeg input without logging values.
   Use its `title`, `duration`, `format_id`, `height`, `resolution`, and
   `audio_only` fields for UI/status. For Audio only, set
   `EngineConfig.video = false` and `audio = true`. Pass the resolved URL to
   FFmpeg without converting metadata fields into local paths.
8. **mpv (`src/playback.rs`, `src/mpv.rs`)**: pass the original URL and
   `mpv_args` to `MpvBackend::open`; append generated args after user options.
   Apply audio-only UI state coherently.
9. **Probing (`src/probe.rs`, `src/mpv.rs`)**: current `probe_checked` calls
   `fs::metadata` and rejects URLs, and `MpvBackend::open` probes its input as
   a local file. Add URL-aware probing or a media-info path before URL playback
   can work. Do not simply remove local-file validation for ordinary files.
10. **Local-only features**: skip local subtitle discovery and other
    `Path`-only operations for remote items; decide separately how URL resume
    positions/history should be stored.
11. **Errors/status**: surface the returned strings through the existing app
    error path. Keep missing-yt-dlp install guidance and no-usable-format Retry
    guidance actionable.
12. **UI-pass tests**: test prompt-every-URL, preselection, Cancel/stale-result
    handling, empty-format Retry, audio-only engine flags, and exact generated
    command arrays with a fake runner. No network or display is needed.

# Handover: playlists, sessions and magnet streaming

This is the short map for the next maintainer. It covers the feature work on
top of the GPUI rewrite, the invariants that keep it correct, and the remaining
ports from the old egui front-end.

## What is implemented

| Feature | Entry point | Storage |
| --- | --- | --- |
| Local `.m3u` / `.m3u8` list playlists | `player::parse_m3u`, `GpuiPlayer::open_requested` | Queue in memory; last queue in settings |
| HLS `.m3u8` media manifests | `player::is_hls_manifest` rejects them as lists, `Engine::open` plays them | Resume position when the stream reports a duration |
| Queue playback | `GpuiPlayer::{play_playlist_item, next_media, advance_next}` | `last_playlist`, `last_playlist_index` |
| Last-session recovery | `GpuiPlayer::restore_session` + `restore_index` | `last_playlist*`, `remember_position` |
| Watch position | `GpuiPlayer::remember_current` | `resume_positions` keyed by file path / URL / magnet |
| Per-file speed | `GpuiPlayer::open_media_titled` and `cycle_speed` | `resume_speeds`; global `speed` is the fallback |
| Magnet streaming | `src/torrent.rs`, `GpuiPlayer::start_magnet`, `poll_torrent` | rqbit cache under `%LOCALAPPDATA%\nova-player\torrents` |
| Native GPUI shell | `src/gpui_app.rs` | Menu bar, icon HUD, queue panel, settings/help modals |

## Invariants

1. **One queue type.** A queue entry is a `PathBuf` that may be a local file, an
   HTTP(S) URL, or a `magnet:` string. Playlist parsing only expands local list
   files; everything else is opened as media.
2. **Save the outgoing item before changing the index or queue.**
   `remember_current` keys positions by the current queue entry. Calling it
   after replacing the playlist writes the old position under the new key.
   `open_requested` therefore calls it first, then uses
   `play_playlist_item` (which does not save again).
3. **Magnet fetch replaces the engine before the queue key changes.** Otherwise
   the periodic 10-second save would key the old media's position under the new
   magnet. `start_magnet` clears the engine; the queue entry is the magnet and
   the resolved stream URL is used only for decoding.
4. **A natural EOF advances only forward.** `advance_next` stops at the last
   item and pauses; `next_media` (button/key) wraps for manual navigation.
5. **Torrent keys are magnets.** Session restore re-adds the magnet rather than
   persisting the loopback stream URL, which changes per run.
6. **The UI thread never waits on metadata.** `start_magnet` starts the local
   rqbit server, then `add_magnet` runs on a worker and is polled by
   `poll_torrent`. Starting the server itself is fast and synchronous.
7. **On restore, set the chosen index before saving.** `restore_session`
   assigns `playlist_index` before its initial `remember_current`; otherwise a
   failed open or an early exit leaves index 0 in the saved session.
8. **rqbit is a child process.** `TorrentServer` is held by the view and killed
   on Drop. The HTTP API binds to `127.0.0.1` on a free port; the peer listener
   also gets a private port so another rqbit/server does not collide.
8. **Hover only switches an open menu.** `hover_switch` never opens a closed
   menu; menu labels open on click. `restore_index` prefers the saved item,
   scans forward, then wraps.

## Verification

```powershell
cargo test
cargo clippy --all-targets -- -D warnings
cargo build --release --bin nova-player
```

- `cargo test` covers M3U BOM/ANSI/HTTP parsing, HLS-manifest rejection, settings
  round-trip/defaults, menu hover and restore-index selection, plus the existing
  FFmpeg smoke tests and the immediate-resume seek test.
- The torrent integration test is skipped unless rqbit is discoverable. To run
  it locally:

```powershell
$env:NOVA_RQBIT = (Resolve-Path vendor\rqbit.exe)
cargo test --lib torrent -- --nocapture
```

  It starts a seeding rqbit server and a player server, resolves a magnet from a
  local peer, streams the bytes and compares them. No public DHT is needed.
- The release EXE is `windows_subsystem = "windows"` (PE subsystem 2). It starts
  on the saved monitor geometry and uses the native Windows caption.
- `tools/fetch-vendor-tools.ps1` fetches `rqbit.exe` and verifies the GitHub
  release SHA256 digest and x64 PE header. Conditional `GITHUB_TOKEN` auth is
  used for GitHub API calls in the installer workflow to avoid anonymous rate
  limits. A local installer build also needs Inno Setup 6.

## Remaining work

- Port the **mpv backend** to the GPUI view. `src/mpv.rs` and the overlay HWND
  helpers in `src/win32.rs` are retained; the current view is native-FFmpeg only.
- Port the **yt-dlp URL prompt** and quality selection (`src/ytdlp.rs` already
  has the Rust core). The GPUI shell has no text input, so this needs a designed
  modal rather than the old egui `UrlUi`.
- Add drag and drop, a full mpv-options editor, and embedded subtitle styling if
  parity with the old UI is required.
- The installer workflow is the only path that produces the bundled rqbit
  artifact; run it for each release and publish the fresh Setup hash/counts.

## Testing habits that saved time

- Always test a playlist by launching the **release** EXE with the `.m3u`, not
  just the parser unit tests: queue order, auto-advance and the window title
  exercise code the parser tests cannot.
- For resume tests, inspect `%APPDATA%\nova-player\settings.json` after 10 s of
  playback; `resume_positions` should contain the current key.
- For torrent tests, point `NOVA_TORRENT_PEERS` at a local seeding peer to make
  the test independent of public trackers/DHT.
- Screenshot the D2 window after changing chrome/HUD layout; clipping and
  painted-under dropdowns do not show up in unit tests.

# Troubleshooting — Nova Player

This is a Windows-only portable app. Causes below are grounded in the current
`src\` code, `docs\YOUTUBE.md` and `QA-REPORT.md`; anything the QA report marks
UNVERIFIED is not presented here as proven. Errors appear in the OSC strip
(full text on hover; Dismiss/Retry buttons at the right). Quit with
Media ▸ Quit or `Q` before moving or replacing files.

## Safe diagnostics (read-only)

```powershell
# Binaries actually visible to this process environment
Get-Command ffmpeg,ffprobe,mpv,yt-dlp -ErrorAction SilentlyContinue | Select-Object Name,Source
yt-dlp --version; mpv --version  # ignore the one that is not installed

# Owned processes (check before an EXE replacement; do not kill processes you do not own)
Get-Process nova-player,mpv,yt-dlp -ErrorAction SilentlyContinue | Select-Object Name,Id,Path,StartTime

# Config and logs
$env:APPDATA
Get-ChildItem "$env:APPDATA\nova-player" | Select-Object Name,Length,LastWriteTime
Get-Content "$env:APPDATA\nova-player\nova.log" -Tail 50

# Path overrides used at startup (empty = auto-detect)
$env:NOVA_MPV; $env:NOVA_YTDLP; $env:NOVA_MPV_LOG

# Monitor layout (for overlay/display questions)
Add-Type -AssemblyName System.Windows.Forms
[System.Windows.Forms.Screen]::AllScreens | Format-Table DeviceName,Primary,Bounds -AutoSize
```

To capture mpv's own diagnostics, set the variable **before** launching, then
reproduce once:

```powershell
$env:NOVA_MPV_LOG = "$env:TEMP\nova-mpv.log"
& .\nova-player.exe
```

## Black video, blank canvas, or "not playing"

| Symptom | Cause | Fix |
| --- | --- | --- |
| URL opens, OSC shows a title/duration, video stays black for many seconds | QA's black-screen root cause: slow yt-dlp metadata (~4.4 s in the cited run) plus network/buffer startup. `core-idle=true` / `vo-configured=false` during loading is **not** end-of-file. | Wait for a real frame and advancing time. `NOVA_MPV_LOG` shows the `--ytdl` arguments and startup/buffering messages; QA's IPC evidence used `file-loaded` and advancing `time-pos` to confirm playback. Retry at a low resolution. No product fix was needed for that incident. |
| Error bar: "mpv exited before its IPC pipe appeared (check the mpv options table)" or "mpv started but its IPC pipe never appeared" | mpv exited during startup, commonly a bad generated option; mpv is launched with `--no-config`, so only Nova's table supplies options. | Reset the recently edited option (the `×` on its row), try Backend ▸ Native, and inspect `NOVA_MPV_LOG`. See "mpv option conflicts" below. |
| Window opens but video area is black/empty with mpv; controls work | mpv renders into a separate top-level overlay HWND positioned from the parent canvas every frame. Minimize, fullscreen or monitor/DPI changes can leave it hidden or misplaced. | Restore/move the main window, wait for repaint, or reopen the file. DPI/mixed-monitor behaviour is only verified on limited setups. |
| "mpv backend selected but mpv.exe was not found" | Backend forced to mpv with no executable found. | Install mpv, set `NOVA_MPV` or Settings ▸ Backend ▸ mpv.exe, or choose Backend ▸ Auto/Native. Restart Nova after a PATH change. |
| Audio plays but no picture (native) | Native option `vid=no` or `video=no`, or no video stream was found. | Clear those mpv option rows; check the file with `ffprobe`. Audio-only files intentionally show a music glyph. |

## yt-dlp missing, quality prompt or URL errors

| Symptom | Cause | Fix |
| --- | --- | --- |
| "yt-dlp was not found. Install it with `winget install yt-dlp`, set `NOVA_YTDLP`, or choose yt-dlp.exe in Settings." | Auto-discovery found no `yt-dlp.exe`. | Install yt-dlp, restart Nova so it inherits the updated `PATH`, or set `NOVA_YTDLP` / Settings ▸ Backend ▸ yt-dlp.exe. Only `.exe` is accepted; `.bat`/`.cmd` overrides are rejected because no shell is used. |
| "invalid ... cookies_from_browser: use a browser identifier such as chrome or firefox (no paths or spaces)" | Settings ▸ Backend ▸ Cookies from expects an identifier, not a profile path. | Enter e.g. `chrome`, `firefox`, `edge`; leave empty for off. The browser may need to be closed first; cookie encryption changes can still block access. |
| "Enter one valid http:// or https:// media URL." | Input validation rejects local paths, multiple URLs, `file://`, embedded whitespace/control characters, credentials in the authority (`@`), and shell-like text. | Paste one clean media-page or direct-media URL. Only the first URL argument is used; playlist expansion is disabled with `--no-playlist`. |
| "Fetching stream info…" ends in "Could not open stream" instead of the quality modal | Metadata failed (60 s deadline, 8 MiB stdout cap) or the backend had no usable formats. The app never invents or substitutes a quality list. | Use the modal's Retry/Cancel; update yt-dlp; try Backend ▸ mpv if native has no single-URL A/V format (native cannot merge DASH). |
| "yt-dlp path contains mpv list delimiters" / "extra argument contains mpv list delimiters" | The mpv argument builder cannot safely quote `,`, `;`, `[`, `]`. | Move `yt-dlp.exe` to a folder without those characters, or remove the offending extra argument / use the native backend. |
| Login, age, geo, or paid-content failure | Access depends on yt-dlp and the user's authorized access; no DRM bypass is implemented. | Configure Cookies from with an authorized browser session, or use content you can access. DRM-marked formats are always excluded. |
| Selected quality fails at playback | The exact format ID disappeared or the resolved URL expired; there is no silent quality fallback. | Retry the URL flow to refresh metadata and prompt again. |

## FFmpeg / ffprobe missing or failing

| Symptom | Cause | Fix |
| --- | --- | --- |
| `tools\build.ps1`: "Required tool 'ffmpeg' was not found on PATH." | Both `ffmpeg` and `ffprobe` are hard build prerequisites. | Install FFmpeg with both binaries on `PATH`, then rerun the script from a new shell. |
| "could not start FFmpeg ... install FFmpeg (including ffprobe) or use the mpv backend" / "-version check" failure | Native backend requires working binaries; ffprobe is resolved next to ffmpeg or from `PATH`. | Reinstall FFmpeg, confirm `ffmpeg -version` and `ffprobe -version`, restart Nova, or switch to mpv. Smoke tests skip silently when FFmpeg is absent, so passing tests do not prove the native backend is installed. |
| URL probe says "expired", "no longer exists", DNS/TLS/timeout | `ffprobe`/FFmpeg classify remote failures from their stderr (403/404/TLS/timeout/network). | See the network and expired-URL rows below. |

## Audio device and sound

| Symptom | Cause | Fix |
| --- | --- | --- |
| "audio output unavailable ... continuing with video only" | Native backend (rodio) could not open an output device; playback degrades to video when video exists. | Check Windows sound settings/default output, reconnect the device, restart Nova. |
| "cannot play audio-only file ... check the audio device" | Same failure with no video to fall back to. | Fix the output device, then reopen the file. |
| "audio output rejected PCM data", "did not drain the final PCM buffer", or "volume control is unavailable" | rodio audio-thread/device failure during native playback. | Reopen the file; if persistent, try the mpv backend, which owns its own audio. |
| Language selection has no effect | Preferred audio/subtitle language fields are stored but are not applied by either backend. | Track selection is not implemented here; use the file's default tracks or mpv option rows. |
| No sound after choosing Audio only on a URL | Native needs audio enabled and video disabled; mpv uses `--vid=no`. | Reopen the URL and choose Audio only again; for mpv check its `audio-device` option. |

## HUD, overlay, wrong display, taskbar icon

| Symptom | Cause | Fix |
| --- | --- | --- |
| Controls/HUD appear on the wrong monitor or follow the wrong window | There is no display selector. The mpv overlay is a separate owned HWND positioned from the main window's client rect in screen pixels each frame; Mica is applied to the main top-level HWND. | Move the Nova main window to the intended monitor; the overlay follows it. Check monitor layout with the `Screen` command above. Mixed-DPI moves are not fully verified. |
| Video on one monitor, controls or error bar on another | Fullscreen/overlay geometry is synchronized from the parent window, with limited DPI verification. | Exit fullscreen (`Esc`) and reopen the file; avoid changing monitor scaling during playback. |
| Transparent/Mica appearance looks wrong | Transparency is read only at startup; Mica requires Windows 11 22H2+ and otherwise falls back to dark. | Restart Nova after changing Appearance settings; launch once with `$env:NOVA_OPAQUE = '1'` to test an opaque window. |
| mpv HUD has no real backdrop blur | mpv's video is a topmost HWND egui cannot sample; only layered alpha/border/shadow are drawn. | Expected limitation, not a defect. Native backend does draw blurred video pixels behind the HUD. |
| Taskbar shows a wrong/cached icon | `main.rs` embeds `assets\nova.rgba` via `with_icon`; Windows and Explorer cache icons, and older docs still claim no icon is embedded. | Re-pin the app or restart Explorer after replacing the EXE. Regenerate artwork with `assets\make_icon.ps1` if needed. mpv's overlay uses `WS_EX_TOOLWINDOW` and intentionally has no taskbar button. |

## Settings corruption, loss, or backup

| Symptom | Cause | Fix |
| --- | --- | --- |
| Startup notice: "Settings were invalid; defaults loaded. Backup: ..." | Invalid JSON was copied to `settings.json.bad` (or `settings.json.bad-<timestamp>` on repeats); the original was not destroyed. | Close Nova, inspect the `.bad` file, copy the desired one back to `%APPDATA%\nova-player\settings.json`, then relaunch. Keep backups until verified. The notice is only shown for 120 s and the event is logged. |
| Settings silently reset after a crash | Saves use a sibling temp file, flush and rename, so a crash cannot leave a half-written file; an unreadable file falls back to defaults. | Restore the `.bad` backup. Check `nova.log` for "could not save settings" or "invalid settings JSON". |
| Manually edited settings break startup | Loaded numbers are not range-validated; e.g. a negative `osc_autohide_secs` can panic when converted to a duration. | Restore the backup or remove the bad value; do not hand-edit except to correct one known field. |
| Slider/volume changes not kept | Writes are coalesced (~400 ms) and flushed on track change/quit. | Click "Save settings" or leave the app open briefly before force-closing. |

## Expired URL / HTTP 403

| Symptom | Cause | Fix |
| --- | --- | --- |
| "resolved URL expired or access was denied; re-resolve the URL/quality and retry" | ffmpeg/ffprobe classify 403/Forbidden from the media host. Signed/direct URLs often expire between metadata and playback. | Use Retry in the OSC or the URL error modal to re-run metadata and get fresh URLs. |
| "the media URL no longer exists" | HTTP 404 classification. | Reopen the URL; if it persists, the site/format is gone. |
| Site needs headers or cookies | yt-dlp headers are forwarded by the native backend, but sites that require `Cookie`/`Referer` often work better in mpv. | Set Cookies from to an authorized browser identifier and use the mpv backend. |
| Quality choice worked once, then fails | Playback uses exact format IDs: no silent fallback to another resolution. | Refresh the quality prompt with Retry. |

## Firewall, DNS, TLS, timeouts

| Symptom | Cause | Fix |
| --- | --- | --- |
| "check DNS, network access, and any required HTTP headers" | Host resolution failed, connection refused/reset, or HTTP 401. | Check connectivity/browser access, proxy and firewall rules, and any required headers. |
| "check the system clock and TLS certificate/trust store" | TLS/SSL/certificate/handshake error. | Correct Windows date/time and trusted root certificates (common on corporate networks). |
| "timed out after 60s" (metadata) or 30s (native stream resolution) / probe 15s URL timeout | Slow site, blocked network, or unresponsive media server. | Retry once, then check the network and yt-dlp version. Timeout and Cancel kill and reap the yt-dlp child. |
| Loopback/local HTTP test works but remote fails | Native header forwarding is covered by a local HTTP smoke test, not internet streaming (`QA-REPORT.md`). | Treat remote failures as site/network issues, not proof the header path is broken. |

## Unsupported codecs, subtitles, corrupt media

| Symptom | Cause | Fix |
| --- | --- | --- |
| "no audio or video streams found" / "decoder exited ... media may be corrupt or unsupported" | ffprobe found only data/subtitle streams, or FFmpeg lacks the codec. | Verify with `ffprobe -v error -show_streams <file>`; install an FFmpeg build with the codec or re-encode (e.g. H.264/AAC). mpv often handles more formats. |
| "unsupported video rotation" | Rotation metadata is not a multiple of 90°. | Re-encode or rotate the file in quarter turns. |
| "decoded streams ended ... before the reported duration; the file may be truncated" | Decode ended early. | Re-download or remux the file. |
| Subtitles missing or unstyled in native playback | Native draws only SRT/VTT sidecars it parsed; no embedded/ASS subtitle rendering or styling; a file opened with subtitles off does not load its sidecar. | Use an `.srt`/`.vtt` with the same name, enable sidecar subtitles, reopen the file, or use mpv (`--sub-auto=fuzzy`). |
| DRM-protected title fails | DRM-marked formats are excluded by design. | Not supported; no workaround in this app. |

## Stale processes and file locks

| Symptom | Cause | Fix |
| --- | --- | --- |
| "The process cannot access the file" when replacing/upgrading the EXE | A `nova-player.exe` instance is still running. | Quit Nova, confirm with `Get-Process nova-player,mpv,yt-dlp`, then replace the file. |
| mpv or yt-dlp process left behind after a crash | Normal shutdown asks mpv to quit and reaps it within ~250 ms, and URL cancellation stops yt-dlp workers; a hard crash can bypass that. | After closing Nova, stop only the remaining processes you own (`Stop-Process -Id <pid>`), then reopen. Do not kill processes belonging to other users or sessions. |

## Slow startup and high CPU

| Symptom | Cause | Fix |
| --- | --- | --- |
| Slow first launch | Native startup checks `ffmpeg -version` / `ffprobe -version`; settings are loaded from disk and the window/wgpu/Mica path initializes. No telemetry or downloads run at startup. | Install FFmpeg locally (not on a network share), keep `settings.json` small, and allow a few seconds. |
| Settings panel sluggish | The panel calls mpv discovery and lowercases/filter 754 mpv option rows while open. | Close the settings panel when not in use; avoid huge `mpv` search terms. |
| High CPU while playing | Native paints at 16 ms (mpv 33 ms, idle 100 ms); 4K RGBA frames are copied and uploaded on the UI thread, and settings/mpv option work can add cost. | Enable hardware decoding, close panels, lower resolution, or use mpv. Check Task Manager for child `ffmpeg`/`mpv` processes. |
| High CPU with no media | Repaint cadence is intentionally 100 ms when idle; no background download runs unless a URL flow is active. | Confirm no URL flow is stuck in "Fetching stream info…"; cancel it. |

## mpv option conflicts

The generated table has 754 options, applied as launch arguments on the **next**
opened file. Nova reserves and ignores: `wid`, `input-ipc-server`,
`input-terminal`, `terminal`, `input-default-bindings`, `input-vo-keyboard`,
`osc`, `keep-open`, `idle`, `force-window`, `vo`, `gpu-context`, `volume`,
`mute`, `speed`, `pause`, `sub-visibility`, `loop-file`, `start`.

| Symptom | Cause | Fix |
| --- | --- | --- |
| Video embedded badly, controls covered, or window behaviour fights Nova | Non-reserved window/embedding options such as `fullscreen`, `ontop`, `title-bar`, `show-in-taskbar`, `include` or `use-filedir-conf` can conflict with the overlay design. | Clear those rows with the `×` reset button, restart the file, or test with Backend ▸ Native. mpv's own `mpv.conf` is not read (`--no-config`). |
| "mpv exited before its IPC pipe appeared" | Invalid user option caused an early exit. | Reset recently added options; `NOVA_MPV_LOG` shows what mpv received. |
| Volume/seek/pause seem to disagree with mpv | Stale table values or a stalled IPC writer; the writer marks the backend unavailable when its bounded queue stays full. | Close and reopen the file; if the error bar offers Retry, use it. |
| Option change does nothing to the current file | Options are launch-time only. | Reopen the file (or restart Nova for appearance/path changes). |

## Logs and privacy

- `%APPDATA%\nova-player\nova.log` — one sanitized, timestamped line per
  event; rotates to `nova.log.1` at 1 MiB. If the file cannot be opened,
  diagnostics go to stderr instead. Panics are recorded as `PANIC` lines.
- `NOVA_MPV_LOG=<path>` — adds `--log-file=<path>` to the mpv process (only
  while the variable is set before launch).
- `NOVA_MPV`, `NOVA_YTDLP` — executable path overrides; `NOVA_OPAQUE=1`
  disables transparency at startup.

**Do not share** raw logs, `settings.json`, mpv logs, screenshots or full error
text without review: they can contain full URLs with query tokens, userinfo,
browser identifiers, `Cookie`/`Authorization`/`Referer` headers, local paths and
resume history (browsing history). Nova redacts userinfo and query tokens from
its own ffmpeg diagnostics and redacts header values in debug output, but
yt-dlp error text can still include site diagnostics and URLs. Trim URLs and
remove cookies/tokens before attaching anything to an issue.

# Nova Player quality audit

## Scope and snapshot

**What this repo does:** Nova Player is a Windows-only eframe/egui media player. It can embed a real `mpv.exe` behind a Win32 overlay and JSON IPC, or decode local media through FFmpeg subprocesses into RGBA video and f32 audio.

**Load assumed:** one interactive desktop user, local files/folders, ordinary H.264/AAC-style media, with 4K media and large subtitle/playlist files treated as realistic edge cases. This is not a server or multi-tenant service.

**Review method:** read-only static review of every executable module under `src/`, plus the tests, build configuration, README, generated mpv option table structure, and relevant dependency source. No GUI was launched. `mpv.exe` is not installed in this environment, so mpv behavior was not exercised.

**Concurrent-edit warning:** other workstreams changed `src/` during this audit. Findings below describe the reviewed snapshot; line numbers are from the final reads around **2026-11-27 19:02 UTC+02:00**. A mid-edit `mpv.rs` rewrite was observed, so mpv lifecycle/IPC findings must be rechecked after that work lands. Transient compile errors from half-applied edits are reported under Verification, not counted as product findings.

## Findings

No **Critical** issue was verified. The highest-risk problems are UI-thread stalls, mpv startup/EOF state handling, and errors that never reach the user.

### High

1. **The idle UI starts two external tools ten times a second** — `src/app.rs:835`, `src/app.rs:906-917`, `src/engine.rs:1639-1641`, `src/probe.rs:348-365`
   - **Status:** Unmitigated. The new tool runner adds timeouts, capped output, and `CREATE_NO_WINDOW`, but it is still called from rendering.
   - **Problem:** With no playback, every 100 ms repaint calls `ffmpeg_available()`. That runs `ffmpeg -version` and `ffprobe -version`, each with two reader threads. A local five-pair timing check took about 325 ms before the newer wrapper was added; the UI now repeatedly pays process/thread startup cost and can visibly stutter even while idle.
   - **Minimal fix:** run the dependency check once at startup or when backend settings change, cache the result, and render the cached status. Never probe tools from the draw path.

2. **mpv startup and buffering are treated as end-of-file** — `src/mpv.rs:151-160`, `src/mpv.rs:339-371`, `src/app.rs:527-543`
   - **Status:** Unmitigated in the reviewed code. mpv property semantics were checked against mpv documentation; the event sequence was not run because mpv is absent.
   - **Problem:** `core-idle` is true before playback starts, while restarting, and while buffering. Observed properties send an initial notification. The reader turns every true `core-idle` into `eof=true`, so a single-item playlist can be paused before the file loads and a multi-item playlist can skip tracks during startup or a seek.
   - **Minimal fix:** do not derive EOF from `core-idle`. Use `end-file` with reason `eof` and/or `eof-reached`, and keep loading/buffering state separate. The existing `loaded` flag can gate startup state.

3. **Media open, seek, speed change, and shutdown still block the UI thread** — `src/app.rs:112-138`, `src/app.rs:164-215`, `src/probe.rs:367-480`, `src/engine.rs:687-724`, `src/engine.rs:926-944`, `src/mpv.rs:241-252`
   - **Status:** Partly mitigated. Probe time is capped, decoder readers have timeouts, and rodio queue clearing was moved away from blocking `Player::clear()`. The calls remain synchronous on the UI thread.
   - **Problem:** Opening a file can wait up to the 15-second probe timeout; mpv connection waits up to 3 seconds and shutdown waits 800 ms plus an unbounded final `wait()`. Native teardown waits up to two seconds per reader. Track changes and slider-driven speed changes can therefore freeze the window for seconds.
   - **Minimal fix:** move probe/open and old-pipeline teardown to a worker, poll completion from the UI, and coalesce speed changes. Keep cancellation and shutdown deadlines bounded.

4. **Native runtime errors are captured but never shown** — `src/engine.rs:833-851`, `src/playback.rs:18-182`, `src/app.rs:504-543`
   - **Status:** Unmitigated integration gap. The engine now has structured fatal/recoverable errors; the facade and UI do not expose them.
   - **Problem:** An invalid `vf`, failed audio decoder, partial frame, or watchdog timeout stores an error and playback ends or falls back. `Engine::error()`/`error_detail()` have no production caller, so the user sees a paused or black window instead of the reason.
   - **Minimal fix:** add a uniform `Playback::error_detail()` and poll it before EOF handling. Show fatal errors and actionable recoverable warnings in the existing OSC error area.

5. **mpv IPC writes can freeze the UI and fail silently** — `src/mpv.rs:114`, `src/mpv.rs:237-252`, `src/mpv.rs:379-387`
   - **Status:** Unmitigated in the reviewed snapshot; this file was being rewritten concurrently and needs re-review.
   - **Problem:** `send()` performs blocking `write_all()` and `flush()` while holding a mutex on the UI thread. Write and flush errors are discarded. stderr is redirected to null, and `end-file` reasons other than `eof` are ignored. A hung mpv can freeze volume/seek/quit; a broken pipe makes Nova report state changes that did not happen; invalid media can leave mpv alive without a useful error.
   - **Minimal fix:** use a bounded writer queue/worker, surface disconnect/write failures, capture a bounded stderr tail, and handle non-EOF `end-file` reasons as errors.

6. **The mpv option table can override Nova-owned controls and embedding** — `src/mpv.rs:24-38`, `src/mpv.rs:77-113`, `src/mpv_options.rs:3561`, `src/mpv_options.rs:3593`, `src/mpv_options.rs:3673`, `src/mpv_options.rs:3745`, `src/mpv_options.rs:3921`, `src/mpv_options.rs:5785`, `src/mpv_options.rs:5881`
   - **Status:** Unmitigated. Argument construction was verified statically; the final effect in mpv was not run.
   - **Problem:** Only a small exact-name denylist is reserved, and user options are appended after Nova's arguments. `pause`, `start`, and `loop-file` can override Nova state; `include` and `use-filedir-conf` can load configuration despite `--no-config`; `fullscreen`, `ontop`, `title-bar`, and `show-in-taskbar` can fight the embedded-window design. Nova's cached `loop_file`, resume position, and pause UI can then disagree with mpv.
   - **Minimal fix:** reserve every Nova-owned control and embedding/window option, reject indirect config loaders in embedded mode, and append enforced arguments after user options. Add a command-construction test for precedence.

7. **Loaded settings are not range-validated and can panic or break playback** — `src/settings.rs:33-59`, `src/settings.rs:111-139`, `src/settings.rs:323-361`, `src/app.rs:548-553`
   - **Status:** Unmitigated. Atomic persistence and corrupt-JSON backup are already present, but valid JSON with invalid values is accepted unchanged.
   - **Problem:** `osc_autohide_secs: -1` is valid JSON and reaches `Duration::from_secs_f32`, which panics. `speed: 0` can make mpv exit before IPC connects; negative or huge subtitle scale can produce invalid font sizes. Volume and resume values are likewise not normalized at load.
   - **Minimal fix:** validate/clamp all numeric settings immediately after deserialization, reject non-finite/out-of-range values with a visible warning, and preserve the original file for recovery.

### Medium

8. **Resume positions and pending settings are lost on ordinary track changes or quick quit** — `src/app.rs:192-201`, `src/app.rs:303-317`, `src/app.rs:409-412`, `src/app.rs:920-925`, `src/settings.rs:99-109`, `src/settings.rs:421-423`
   - **Status:** Unmitigated.
   - **Problem:** `open_file()` drops the old playback before saving its position, so switching from A to B loses A's resume point. Dirty volume/speed changes are saved only after 400 ms and are not flushed by `on_exit`; quitting quickly with no playback, or with resume disabled, loses them. The Settings save button also uses log-only `save()`, so a failed write can look successful.
   - **Minimal fix:** save the outgoing track before replacing playback, flush dirty settings in `on_exit` regardless of resume state, and use `try_save()` for user-initiated saves with an on-screen error.

9. **Playlist removal desynchronizes the selected row from playback** — `src/app.rs:719-724`, `src/player.rs:88-103`
   - **Status:** Unmitigated integration gap. A corrected `Playlist::remove()` exists, but the UI still calls `Vec::remove()` directly.
   - **Problem:** Removing an item before the current index leaves the index pointing at the next track while the old track keeps playing. Removing the current item leaves playback on the removed file while the UI highlights its successor, or highlights nothing after the final removal.
   - **Minimal fix:** call `Playlist::remove()`. If the removed item was current, save its resume point and either open the successor or stop and clear playback.

10. **Choosing a native speed restarts both FFmpeg pipelines twice** — `src/app.rs:1025-1039`, `src/engine.rs:732-750`, `src/settings.rs:199-202`, `src/playback.rs:32-42`
    - **Status:** Unmitigated.
    - **Problem:** The speed combo calls `set_speed()` inside the selection closure and again afterward. Every native speed change kills and respawns video and audio even when the speed is unchanged. Applying default settings causes another restart, and opening with a resume point causes a third.
    - **Minimal fix:** keep one speed-change call, make equal speeds a no-op, avoid the initial settings restart, and debounce slider changes. Video pacing already reads shared speed and does not inherently require a video respawn.

11. **The native backend applies several mpv options with different meanings** — `src/settings.rs:174-202`, `src/settings.rs:225-232`
    - **Status:** Unmitigated.
    - **Problem:** Any specific mpv `hwdec` API becomes FFmpeg `auto`; `loop-file=3` becomes an infinite native loop; numeric `audio`/`video` aliases are ignored; mpv track IDs are treated as FFmpeg stream indexes; mpv `vf`/`af` syntax is passed directly to FFmpeg. Files with non-matching MKV track IDs or mpv-specific filters can select the wrong track or fail.
    - **Minimal fix:** implement and document only the exact supported subset, parse aliases explicitly, preserve finite loop counts, validate track IDs against probe data, and label unsupported values instead of silently approximating them.

12. **The native frame path copies and converts full RGBA frames on the UI thread** — `src/engine.rs:972-1055`, `src/engine.rs:1048`, `src/app.rs:511-524`, `src/app.rs:906-917`, `src/engine.rs:27`
    - **Status:** Partly mitigated. Queues are bounded and frame size is capped at 512 MiB, but allocation and upload costs remain high.
    - **Problem:** Each 3840×2160 frame is about 33 MiB. The reader clones it, `ColorImage::from_rgba_unmultiplied` allocates and converts every pixel, then wgpu uploads it. Several queued/live frames can consume hundreds of MiB. The UI also requests 16 ms repaints even for 24/30 fps video, and `vec!` can still abort on allocation failure near the cap.
    - **Minimal fix:** reuse buffers where possible, use fallible reservation, cap upload resolution or move to GPU zero-copy, and repaint when a new frame arrives at the media cadence.

13. **The settings panel repeats expensive discovery and text work every frame** — `src/settings.rs:300`, `src/settings.rs:391-405`, `src/settings.rs:439-454`
    - **Status:** Unmitigated.
    - **Problem:** Every settings frame searches mpv candidates with filesystem checks, sorts the section list, lowercases option documentation for search, and clones option values/docs for all 754 expanded rows. This can make the settings panel much slower than playback.
    - **Minimal fix:** cache mpv discovery, sections, and normalized search text; rebuild filtered rows only when the query or option data changes.

14. **Appearance settings and overlay state are only partially applied** — `src/main.rs:13-20`, `src/app.rs:450-471`, `src/settings.rs:354-361`, `src/win32.rs:78-105`
    - **Status:** Static gap verified; visual result unverified.
    - **Problem:** Transparency is read only at startup. Mica is applied once when enabled and never removed. Always-on-top changes the eframe parent, while mpv uses a separate top-level overlay positioned with `SWP_NOZORDER`; the overlay's z-order is not explicitly synchronized. Minimize/fullscreen transitions also have no explicit overlay-state handler.
    - **Minimal fix:** apply/remove backdrop state when settings change or label those settings restart-required. Explicitly reconcile overlay z-order and visibility with parent window state.

15. **Two keyboard paths have concrete correctness bugs** — `src/app.rs:347-374`, `src/app.rs:979-990`
    - **Status:** Unmitigated.
    - **Problem:** A keyboard change to the seek slider sets `scrub`, but commit happens only on `drag_stopped()`, leaving the displayed position stuck and the OSC pinned open. `Num9` is both volume-down and seek-to-90%, so one key press performs both actions.
    - **Minimal fix:** commit or cancel `scrub` on keyboard change/lost focus, and assign `9` to only one action.

16. **Prominent language and subtitle controls do not do what the UI implies** — `src/settings.rs:47-48`, `src/settings.rs:344-350`, `src/app.rs:203-205`, `src/app.rs:1046-1063`, `src/subs.rs:32-41`
    - **Status:** Unmitigated.
    - **Problem:** Preferred audio/subtitle languages are never read by either backend. A native file opened with subtitles disabled never loads its sidecar, so enabling CC later cannot show it. `Subtitles::active()` returns only the latest-starting cue, hiding simultaneous overlapping cues. Dropped subtitle parse errors are silently discarded.
    - **Minimal fix:** map language preferences to actual track selection or remove the controls, load sidecars independently of visibility, render all active cues, and show explicit subtitle load errors.

### Low

17. **mpv startup/lifecycle and pipe hardening have small but real gaps** — `src/mpv.rs:74-75`, `src/mpv.rs:121-136`, `src/mpv.rs:325-332`, `src/mpv.rs:408-411`
    - **Status:** Unmitigated in the reviewed snapshot; pipe ACL and cross-user reachability are **unverified** because mpv is absent.
    - **Problem:** If IPC cloning fails after spawn, the child is not killed/reaped. The pipe suffix is only nanoseconds since the second, the reader thread is detached, and `read_line()` has no line limit. These are mostly same-user robustness issues, not a verified privilege-boundary break; mpv documents IPC as insecure.
    - **Minimal fix:** add a post-spawn cleanup guard, use an OS-random or collision-checked identifier, cap IPC line size, and track/join the reader during shutdown.

18. **Playlist insertion/navigation can scale poorly and block on filesystems** — `src/player.rs:20-47`, `src/player.rs:64-76`, `src/app.rs:112-138`
    - **Status:** Unmitigated.
    - **Problem:** `add()` compares every existing path using lowercase allocations, so adding N files is O(N²). Next/previous calls `is_file()` for candidates on the UI thread; a network share or dead drive can stall navigation.
    - **Minimal fix:** keep a normalized-path set for deduplication and perform folder scans/stat checks off the UI thread with cached results.

19. **Non-Unicode Windows arguments can panic, and a file literally named `-` is unsafe to open** — `src/main.rs:39-42`, `src/mpv.rs:113`, `src/engine.rs:514-515`, `src/engine.rs:594-595`
    - **Status:** Unmitigated.
    - **Problem:** Windows paths can contain unpaired UTF-16, but `std::env::args()` panics on non-Unicode arguments. A legal relative file named `-` is still treated as stdin by mpv/FFmpeg even after mpv's `--`.
    - **Minimal fix:** use `args_os()` and pass an absolute or `.\`-prefixed path to backends.

20. **Icon-only controls lack accessible names, and contrast is unverified** — `src/app.rs:570-588`, `src/app.rs:711-713`, `src/app.rs:996-1070`, `src/theme.rs:7-13`, `src/theme.rs:50-65`
    - **Status:** Static accessibility gap; screen-reader output and contrast were not tested.
    - **Problem:** Titlebar close/minimize/maximize and playlist remove use private-use icon glyphs without text labels; the titlebar and remove controls also lack tooltips. If `SegoeIcons.ttf` is unavailable, the fallback font can show tofu. Dim gray text over variable Mica/wallpaper may fail contrast.
    - **Minimal fix:** provide text/accessible labels and tooltips, visible keyboard focus, a bundled fallback icon set, and verify contrast over light and dark backdrops.

## Already mitigated or verified safe in the reviewed code

- **Settings corruption:** sibling temp write, flush, rename, and corrupt-file backup exist at `src/settings.rs:111-170` and `src/settings.rs:236-254`, with tests. Remaining persistence issues are in findings 7 and 8.
- **Probe/tool exhaustion:** timeouts, 4 MiB output caps, stderr draining, and no console window exist at `src/probe.rs:12-14` and `src/probe.rs:367-502`. They still run on the UI thread.
- **Subtitle resource/parser safety:** 20 MiB file cap, UTF-16 LE/BE handling, timestamp validation, and an end-time index exist at `src/subs.rs:9`, `src/subs.rs:26-87`, and `src/subs.rs:96-131`, with substantial tests.
- **Native queues/errors:** video and audio queues are bounded; stderr is drained and capped; watchdogs and structured errors exist in `src/engine.rs:24-31`, `src/engine.rs:1249-1348`, and `src/engine.rs:1397-1467`.
- **Video geometry:** checked frame-size arithmetic, a 512 MiB cap, autorotation dimension swap, and an unconditional final scale exist at `src/engine.rs:501-521`, `src/engine.rs:1598-1637`, and `src/probe.rs:203-218`.
- **Command injection:** mpv receives each path as one `Command` argument after `--`; FFmpeg receives it after `-i`; no shell is used. IPC commands are JSON values, not concatenated command strings. Findings 6 and 19 are option-precedence/path-edge issues, not shell injection.
- **Overlay focus/taskbar intent:** the overlay uses `WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT` (`src/win32.rs:53-75`). Actual z-order, DPI, and taskbar behavior remain unverified.
- **A/V timing limitation is explicit:** native pacing is wall-clock based, not PTS-driven (`src/engine.rs:6`). VFR and long A/V drift are acknowledged limitations, not presented here as newly discovered defects.

## Concrete missing tests

1. **Idle UI test:** assert that repeated no-media frames do not spawn `ffmpeg`, `ffprobe`, or tool-reader threads.
2. **mpv fake-server lifecycle test:** feed initial `core-idle=true`, buffering transitions, `file-loaded`, EOF, loop, and `end-file/reason=error`; assert no startup pause/skip and correct final state.
3. **mpv command construction test:** user `pause/start/loop-file`, `include`, `use-filedir-conf`, and window options cannot override reserved Nova arguments; paths with spaces and leading dashes remain one argument.
4. **mpv failure tests:** blocked/disconnected writer does not block the UI; write failures surface; connection timeout and post-spawn clone failure reap the child; repeated open/close leaves no process, handle, or thread growth.
5. **Named-pipe Windows test:** verify the actual DACL and whether another user/integrity level can connect or pre-create the guessed name.
6. **Runtime-error UI test:** invalid native filter and failed audio pipeline produce a visible error before EOF handling.
7. **Settings validation/persistence tests:** negative/huge OSC delay, zero speed, invalid subtitle scale, failed save reporting, quick quit with dirty settings, and resume preservation across track switches.
8. **Playlist integration test:** remove before current, remove current, remove last, and remove all; assert playback and highlighted row stay synchronized.
9. **Speed test:** one combo selection causes exactly one speed update; equal speed causes no respawn; slider drag is coalesced.
10. **Keyboard test:** seek slider commits on keyboard change/lost focus; `9` triggers one documented action; all icon buttons expose names.
11. **Native media stress test:** 4K frame memory/upload budget, dynamic resolution, VFR A/V drift, malformed high dimensions, and missing audio device with video.
12. **Subtitle UX test:** simultaneous overlapping cues, enabling CC after opening with subtitles off, dropped invalid subtitle error, and common Windows ANSI-encoded SRT.
13. **Startup path test:** non-Unicode Windows argument and a real file named `-` open without panic or stdin confusion.
14. **Manual Windows integration matrix:** 100/125/150/200% DPI, mixed-DPI monitor moves, Mica on/off, transparency, always-on-top, fullscreen, minimize/restore, taskbar preview, and custom titlebar resize/double-click.

## Verification performed

- An early complete run passed **19 unit tests and 7 smoke tests**; `cargo clippy --all-targets -- -D warnings` was clean at that point.
- After concurrent fixes, `cargo test --test smoke` passed **10/10**.
- The last complete `cargo test --all-targets` run compiled and passed **46/47 unit tests**. `engine::tests::final_partial_pcm_is_truncated_to_complete_stereo_frames` failed because it expected one NaN f32 to survive even though it is half of a stereo frame; `decode_pcm` correctly returned no complete sample. Smoke tests did not run in that invocation because the lib test failed first.
- A `cargo clippy --all-targets -- -D warnings` run during concurrent edits failed on `video_reader` having eight arguments and three test uses of `.err().expect()`.
- Later `cargo check` caught a half-applied `mpv.rs` child-management rewrite. This is evidence that the tree was moving during review, not a stable product defect. Re-run build, tests, and clippy after concurrent edits settle.

## Not checked

- No GUI, real mpv process, audio device, screen reader, or multi-monitor/DPI session was exercised.
- No long-running stress/profiling run was performed.
- All executable Rust logic was reviewed. The generated `mpv_options.rs` was checked for option-name parity with the bundled manual (754/754) and risky entries, not every line of generated prose.

## Verdict

The native decode/probe/subtitle core has useful tests and several newly added safety nets. It is not ready to call stable until the High findings are fixed: stop per-frame tool probing, separate mpv buffering from EOF, move blocking work off the UI thread, surface runtime errors, and make mpv IPC/options fail safely.

**Lean:** `backend_label`, `native_available`, `screenshot_dir`, `Engine::extra_args`, and `Engine::subtitle_track` have no production caller/use and are deletion candidates. No dependency removal is justified by this audit.

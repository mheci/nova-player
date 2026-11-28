# Nova Player — performance audit (read-only, headless)

**Date:** 2026-11-28 · **Scope:** source analysis + headless microbenchmarks. No GUI/display was used, no source file was edited, the app was never launched.

**Environment:** Windows, AMD Ryzen 7 5700G (8C/16T), rustc 1.100.0. Microbenchmarks compiled with `rustc -O --edition 2021` in `%TEMP%\opencode\nova-perf` (standalone harnesses against a byte-copy of `src/mpv_options.rs` and real `ffmpeg`/`ffprobe` from WinGet). Timings are wall-clock, warm, and **machine-specific**; treat them as relative costs, not absolute budgets.

**Line-number caveat:** `src/url_ui.rs`, `src/engine.rs` and `src/probe.rs` were being edited by another agent during this audit (mtimes 21:21–21:24). Line numbers below are as read at ~21:25; hot paths were re-verified after the edits.

**Tests not run successfully:** `cargo test --release` and `cargo check --release` **fail to compile** at this snapshot (14 lib errors): `url_ui.rs` `State` variants missing new field `focus_pending` (lines 143, 671, 691, 767, 798, 823, 885, 1013, 1122, 1152, 1179), `url_ui.rs:6` unresolved `std::sync::Receiver`, `url_ui.rs:302` type inference, `app.rs:1176` arity mismatch against `settings.rs:337`, `probe.rs:313` temporary dropped while borrowed. These are concurrent-edit artifacts, not performance findings. No unit-test, integration-test or GUI timing was possible; all numbers below are synthetic harness measurements or code-derived estimates.

---

## Summary (ranked)

| # | Issue | Location | Impact | Fix cost |
|---|-------|----------|--------|----------|
| 1 | Two fresh full-frame RGBA allocations + copies per native video frame | `engine.rs:1128-1141`, `app.rs:833-837` | **~6 ms/frame at 1080p, ~27 ms/frame at 4K; ~36% / ~81% of one core** | Low–medium |
| 2 | Open / seek / speed change do probe + 2 process spawns synchronously on the UI thread | `app.rs:451`, `engine.rs:776-820`, `engine.rs:546-738` | **~115 ms per seek/speed; ~190–240 ms per native open** as a UI freeze | Medium |
| 3 | HUD backdrop downsample runs on the UI thread every 150 ms | `app.rs:844-855`, `app.rs:1798-1830` | **0.8 ms at 1080p, 9.5 ms at 4K**, 6.7×/s → 4K hitches | Trivial |
| 4 | `SetWindowPos` + `ShowWindow` on mpv overlay every repaint (33 ms) | `app.rs:1331-1344`, `win32.rs:99-125` | ~30 OS calls/s; estimate, not measured | Trivial |
| 5 | Settings panel recomputes PATH scan + 754-option filter on every repaint | `settings.rs:383`, `settings.rs:501-505`, `mpv.rs:312-344` | **0.12 ms + 0.19–0.22 ms/frame** while open; 338 KB of doc lowercasing per query | Trivial |
| 6 | Startup does two settings loads, two `ffmpeg -version` spawns, 1.43 MB of font reads | `main.rs:15`, `app.rs:102`, `app.rs:140`, `theme.rs:65-96` | **~60 ms** dependency check + small I/O, all on startup path | Low |

Explicitly **not** recommended (measured or inspected and fine): the rotation `scale` filter, mpv IPC queue/writer, audio chunking/backpressure, subtitle lookup, pacing sleeps, stderr draining, log rotation. See "Non-issues" below.

---

## 1. Startup

| Path | Evidence | Cost |
|------|----------|------|
| Settings load | `Settings::load()` in `main.rs:15` (for `window_transparent`) and again in `app.rs:102` (`NovaPlayer::new`) | Two reads + JSON parses of `%APPDATA%\nova-player\settings.json`; small (<1 ms), but duplicated. |
| Icon | `main.rs:25-29`: `include_bytes!("../assets/nova.rgba")` → 256 KiB `Vec` copy into `IconData` | Trivial (~0.1 ms). |
| Fonts | `theme.rs:65-96`: `std::fs::read` of `C:\Windows\Fonts\segoeui.ttf` (960,076 B) and `SegoeIcons.ttf` (472,516 B), then `ctx.set_fonts` | **~1.43 MB** read; from OS cache likely <1 ms, but first-paint glyph-atlas build with icons appended to the proportional family is a one-time cost (**estimate**, not measured headlessly). |
| ffmpeg/ffprobe discovery | `app.rs:140` calls `engine::ffmpeg_available()` → `probe.rs:626-643`: `ffmpeg -version` and `ffprobe -version` through `run_output` (`probe.rs:645-753`), cached in `FFMPEG_STATUS` (`OnceLock`) | Measured **29.3 ms + 29.6 ms** per process (spawn + drain + 10 ms poll in `run_output:721`) → **~60 ms on the startup path**. Cached afterwards — good. |
| mpv discovery | `mpv::find_mpv()` (`mpv.rs:312-344`) only runs on open or settings-render (`settings.rs:383`), not at startup | Measured **0.12 ms/call** when mpv is absent (PATH has 36 entries). |
| yt-dlp discovery | `ytdlp::find_ytdlp()` only on URL resolution (`ytdlp.rs:441-448`) | Not on startup path. |
| Window init | `eframe::run_native` + Wgpu renderer (`main.rs:16-34`), Mica applied once in `app.rs:760-763` | **Not measured** (no display). |

**Minimal fixes (high-value only):**
- Pass the `Settings` value loaded in `main` into `NovaPlayer::new` (or expose a `Settings::cached()` accessor) to remove the duplicate load. One line at each call site.
- Defer `engine::ffmpeg_available()` to a background thread; the UI already tolerates `ffmpeg_ok == false` with a label (`app.rs:1280-1287`). Moves ~60 ms off the startup path.
- `find_mpv()` → `OnceLock<Option<PathBuf>>` (mirrors `settings.rs:570` `sections()`). Removes 0.12 ms per settings repaint.
- **Verification:** wrap each startup step with `Instant`/`diag::info` behind an env flag and compare before/after; no GUI needed for the JSON/process steps.

---

## 2. Native playback

### 2a. Per-frame RGBA copy/allocation — biggest hot spot

`engine.rs:1128-1141`: the video reader keeps one reusable `buf`, reads each decoded frame into it, then allocates a **new** `Vec<u8>` (`try_reserve_exact(frame_size)`) and copies the whole frame into it:

```rust
let mut rgba = Vec::new();
rgba.try_reserve_exact(frame_size)?;
rgba.extend_from_slice(&buf);   // full 8.3 MB copy at 1080p
```

`app.rs:833-837` then builds `egui::ColorImage::from_rgba_unmultiplied([w,h], &frame.rgba)`, which **copies again** into `Vec<Color32>` (`epaint-0.37.0/src/image.rs:113-125`, 2 M pixel conversions at 1080p), before `TextureHandle::set` uploads to the GPU.

Measured (standalone, same machine):

| Operation | 1920×1080 (8.29 MB) | 3840×2160 (33.2 MB) |
|-----------|--------------------:|--------------------:|
| Fresh `Vec` reserve + copy (engine pattern) | **2.99 ms** | **14.38 ms** |
| Reused `Vec::copy_from_slice` | 0.33 ms | 2.33 ms |
| `ColorImage::from_rgba_unmultiplied` equivalent | **2.96 ms** | **12.66 ms** |
| GPU texture upload | not measured (no display) | not measured |

At 60 fps that is ~**6 ms × 60 = 360 ms/s (~36% of one core)** at 1080p; at 30 fps 4K it is ~**27 ms × 30 = 810 ms/s (~81% of one core)**, before decode.

**Minimal fix:** pool the reader's frame buffers. The channel is bounded to 2 (`engine.rs:385`), so a 3–4 slot pool of `Vec<u8>` reused by `video_reader` (return a buffer when `try_recv_frame` drops a frame) removes ~2.7 ms/frame at 1080p and ~12 ms/frame at 4K. The `ColorImage` copy is intrinsic to egui's `Vec<Color32>` API — **do not** attempt a renderer rewrite for it.

**Verification:** harness numbers above; after the change, assert allocation count/byte counter in a debug build over 100 synthetic frames, and re-run the harness with a pooled buffer.

### 2b. Channel, audio, pacing, stderr

| Aspect | Code | Assessment |
|--------|------|------------|
| Video queue | `sync_channel::<VideoFrame>(2)` at `engine.rs:385`; `try_recv_frame` drains up to 9 and keeps newest (`engine.rs:974-982`) | Good: bounded, low latency, no stale-frame pileup. `try_send` retry sleeps 5 ms when full (`engine.rs:1215`) — negligible. |
| Audio chunk | 2048 samples = **42.7 ms** at 48 kHz (`engine.rs:1228-1229`); `decode_pcm` allocates a 16 KB `Vec<f32>` per chunk (`engine.rs:1391-1396`) | ~0.38 MB/s of small allocations — negligible. |
| Audio backpressure | `AUDIO_QUEUE_LIMIT = 8` (`engine.rs:30`) ≈ **341 ms** queued; 5 ms sleep loop (`engine.rs:1338-1342`) | Good, bounded. |
| Volume worker | 10 ms polling thread (`engine.rs:259-276`), detached on drop (`engine.rs:292-297`) | ~100 wakeups/s, trivial. |
| Pacing | `frame_dt = 1/fps/speed`, sleeps only when ahead (`engine.rs:1192-1198`); pauses use 10 ms sleeps (`engine.rs:1119-1123`) | Correct and cheap. Wall-clock/PTS-free sync is a design limitation, not a perf bug. |
| stderr draining | Dedicated `BufReader::read_line` thread per decoder (`engine.rs:1469-1527`), capped at 8 KB, URL redacted per line | `-v error` means few lines; no UI-thread blocking. Good. |
| Watchdogs | 250 ms poll per pipeline (`engine.rs:1647`) | Trivial. |

### 2c. Seek / speed respawn and open cost

`restart_at` (`engine.rs:776-820`) is used by **both** `seek()` and `set_speed()`: it terminates both ffmpeg children, waits for reader shutdown (up to 500 ms each, `engine.rs:1058-1068`), clears the audio queue, then calls `spawn_pipelines` — i.e. **two fresh ffmpeg processes** plus reader/watchdog/stderr threads. Speed changes use `-af atempo=...` (`engine.rs:1733-1753`), which could not be changed without a restart because ffmpeg stdin is disabled; the restart is intentional but costly.

Measured:

| Sequence | Cost |
|----------|-----:|
| `ffmpeg -version` + `ffprobe -version` | 58.9 ms together |
| `ffprobe -show_format -show_streams` (local 1080p) | 37.6 ms |
| ffmpeg video decoder spawn + 4 RGBA frames **with** `scale=1920:1080` | 103.3 ms |
| ffmpeg video decoder spawn + 4 RGBA frames **without** scale | 103.9 ms |
| ffmpeg audio decoder spawn + 200 ms f32le | 43.0 ms |
| Two decoder respawns (= seek/speed change) | **114.1 ms** (+ child termination / reader wait, **estimate** ~10–50 ms) |
| Full native open (-version ×2 + probe + 2 decoders) | **241.7 ms** (≈190 ms in-app because -version is cached) |

`open_file` calls `Playback::open` directly from `ui()` (`app.rs:451`), as do drag-drop, playlist-next and EOF advance. `engine.rs:318` itself says "Call this from a worker thread rather than directly from the UI paint loop."

**Minimal fix:** move native `Playback::open` and `restart_at` onto a worker thread with a `pending_playback: Option<Result<Playback,String>>` slot polled in `ui()`, reusing the existing `pending_open` pattern (`app.rs:766-772`). Keep mpv opens on the UI thread (they need the HWND). Do **not** try to make seek incremental without restarting ffmpeg — that is a redesign.

**Verification:** instrument `diag::info` timestamps around open/seek with a test media file; compare UI-frame gaps before/after via an egui frame-time counter (does not require a visual check).

### 2d. Rotation scale filter — no action

The unconditional `filters.push(format!("scale={w}:{h}"))` (`engine.rs:585-589`) exists to guarantee autorotated canvas size. Measured 103.3 ms with vs 103.9 ms without at native size — **no measurable penalty** (swscale fast-paths same-size copies). Keep it.

---

## 3. mpv backend

| Aspect | Code | Assessment |
|--------|------|------------|
| Process spawn | `mpv.rs:91-142`, one process, `--no-config` | Single spawn, cheaper than native's two. Not measured (mpv not installed on this machine). |
| IPC pipe connect | `mpv.rs:488-504`: 25 ms sleep loop, up to **900 ms** | Bounded, one-time. Worst case a stalled mpv costs 900 ms on the UI thread — **estimate**, not measured. |
| IPC queue | `sync_channel::<Value>(64)` + dedicated writer thread (`mpv.rs:348-384`), drop-on-full with 7-strike dead-backend detection (`mpv.rs:464-485`) | Correct backpressure; no unbounded growth. Do not change. |
| Property updates | `observe_property` ×4 (`mpv.rs:174-181`); JSON parsed on a reader thread into atomics (`mpv.rs:390-459`) | No polling of mpv from the UI thread — good. |
| Repaint | `app.rs:1363-1369`: **33 ms** while mpv plays vs 16 ms native, 100 ms idle | 30 Hz UI while mpv handles video itself; acceptable, but see overlay below. |
| Overlay placement | `app.rs:1331-1344` → `win32.rs:99-125`: `ClientToScreen` + `SetWindowPos` + `ShowWindow(SW_SHOWNOACTIVATE)` **every repaint** | ~30 sets/s, even when geometry is unchanged. OS call cost **estimate ~5–50 µs each** (no display to measure). Minimal fix: cache last screen rect + visibility in `NovaPlayer` and skip if identical; recompute when the parent moves (the cached screen rect naturally changes). |
| Shutdown | `mpv.rs:269-292`: `quit` + 250 ms reaper thread, `Drop` calls it | Non-blocking; threads terminate. Good. |

**Recommendation:** only the overlay caching fix (trivial, measurable with an API trace). Leave the IPC design alone.

---

## 4. UI

| Aspect | Code | Measurement / assessment |
|--------|------|--------------------------|
| Settings virtualization | `settings.rs:516-524`: `ScrollArea::show_rows` with fixed `MPV_ROW_H = 18` (`theme.rs:41`) | **Effective** — only visible rows are laid out; the comment about "754 full rows" is accurate. No change. |
| 754-option filter | `settings.rs:501-505`, `option_matches` at `538-548` | Table has **754 options, 338,417 doc bytes, max doc 11,208 B, 748 choice entries**. Empty query: 0.0002 ms (fast path). Non-empty query: **0.190–0.221 ms per call** because `opt.doc.to_lowercase()` allocates ~338 KB each time. It is inside `ui()`, so it re-runs on **every repaint** while settings is open, not just on keystrokes — ~13 ms/s at 60 fps, ~20 MB/s of short-lived allocation. Per-keystroke cost itself is fine. Minimal fix: cache `filtered` indices keyed by `(query, section)` and recompute only when either changes. |
| mpv discovery in panel | `settings.rs:383` calls `find_mpv()` every repaint | **0.12 ms/call** measured; cache with `OnceLock`. |
| Font / shape counts | `theme.rs:65-96` installs `segoe-ui` + `SegoeIcons` into the proportional family; OSC uses ~20 icon codepoints (`theme.rs:44-63`) | 1.43 MB read at startup; glyph-atlas cost **estimate**, unmeasured. No speculative change. |
| Repaint policy | `app.rs:1360-1375` | native playing 16 ms, mpv playing 33 ms, idle 100 ms. Idle 10 Hz repaint is a small constant cost; acceptable for responsiveness. Native repaints 60 Hz even for 24/30 fps video, so ~half the paints show no new frame — combined with issue #1 this amplifies copying, but frame-driven repaint is a larger change; **no recommendation**. |
| HUD blur | `app.rs:844-855`, `1798-1830` | 32 px wide, box-average with `step_by(2)` over each source tile. Measured **0.81 ms at 1080p, 9.45 ms at 4K**, called every 150 ms → ~6.7 hitches/s; at 4K that is ~10 ms of UI-thread work per hitch. Minimal fix: sample one pixel per tile (measured **0.0007 ms**, ~1000× faster) or scale the stride with source size. Visually equivalent for a heavily upscaled backdrop. |
| Subtitle segment lookup | `subs.rs:37-45`, `52-91` | `partition_point` + segment-tree search = O(log n); good. The `str::to_owned` at `app.rs:1222` and `text.clone()` at `app.rs:1295` allocate twice per frame while a cue is active — negligible, no action. |

---

## 5. Memory / leaks

Code inspection only (no long-running process was launched):

- **Queues/caches:** video channel bounded at 2 (`engine.rs:385`); audio queue capped at 8 chunks (`engine.rs:30`); mpv IPC at 64 (`mpv.rs:361`); logs rotate at 1 MiB (`diag.rs:12`, `95-100`). All bounded.
- **Repeated open/seek:** `kill_children()` terminates children and `std::mem::take`s the reader-done receivers (`engine.rs:1049-1070`); `restart_at` drains stale frames (`engine.rs:787-789`); each generation gets a fresh `Arc<Shared>` and old threads observe `stop`. No unbounded growth found.
- **Backend switch:** `AudioVolume::stop` detaches its worker, which exits within 10 ms (`engine.rs:292-297`); mpv `shutdown` reaper exits within 250 ms (`mpv.rs:278-291`); IPC writer exits when its sender drops. No thread leak found.
- **Playlist:** dedup on add (`player.rs:21-25`), removals keep index valid. `resume_positions` (`settings.rs:57`) grows with distinct played files and is persisted — bounded by library size, ~tens of KB for thousands of files; **not** worth changing.
- **Unverified:** actual heap growth under hundreds of open/seek/backend-switch cycles would need a long GUI run with a heap profiler; **not tested**.

---

## Non-issues (checked, no recommendation)

- **Rotation scale filter:** measured equal cost with/without at native size (103.3 vs 103.9 ms). Required for autorotation.
- **mpv IPC/writer:** bounded, dedicated thread, drop-on-full — correct.
- **Audio chunk/backpressure:** 42.7 ms chunks, 341 ms cap — reasonable.
- **stderr draining:** dedicated threads, 8 KB cap — no UI blocking.
- **Pacing sleeps:** proportional, no busy-spin.
- **Subtitle lookup:** O(log n).
- **HUD fill/shadow:** egui alpha layers, not a real backdrop blur — cheap by design.
- **`show_rows` virtualization:** working as intended.

---

## Appendix — measurement harnesses

All harnesses are in `C:\Users\ash\AppData\Local\Temp\opencode\nova-perf` (outside the repo). They use a byte-copy of the generated option table with the leading `//!` lines converted to `//` (no repo edit):

- `bench.rs` — option table stats, 754-option filter loop, 1080p/4K alloc/copy and blur loops.
- `copy2.rs` — fresh allocation vs reused buffer copy.
- `colorimage.rs` — `ColorImage::from_rgba_unmultiplied` equivalent.
- `spawn.rs` — real `ffmpeg`/`ffprobe` spawn+work timings, PATH discovery loop.
- `final.rs` — current vs single-sample HUD blur, decoder respawn cost.
- `test1080av.mp4` — 2 s 1920×1080 H.264 + AAC test clip generated with `ffmpeg -f lavfi` for the spawn tests.

Reproduction: `rustc -O --edition 2021 <file>.rs -o <file>.exe && .\<file>.exe`.

**Not measured (require a display / running app):** Wgpu texture upload cost, actual repaint frame times, `SetWindowPos` syscall latency, font-atlas build, mpv startup (mpv is not installed here), end-to-end seek latency including rodio queue clearing.

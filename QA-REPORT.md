# QA Report — floating OSC, URL playback, monochrome/Mica pass

Date: 2026-11-28. Live GUI work used **only non-primary `\\.\DISPLAY2`** (AOC
27G42E, bounds 2560,217,1920x1080, work area y=217..1265). DISPLAY1 was never
launched into, captured, moved to, or inspected. Config was backed up before
every live run and restored; final backend is `Mpv`.

**Correction:** an earlier report claimed mpv URL playback was running from a
title/duration screenshot. That claim is **withdrawn** — the capture was taken
before buffering. See the URL section below for the real frame/time evidence.

**Bandwidth:** after the user's explicit policy, all streaming tests used the
lowest offered resolution (144p video + audio) and a 19-second clip; no HD or
"Best available" selection was used in the final runs, and no identical stream
was repeatedly reloaded. Native header forwarding is covered by the local HTTP
smoke test, not internet streaming.

## Headless (final state)

| Command | Result |
|---|---|
| `cargo check --all-targets` | PASS |
| `cargo test` run 1 + run 2 | PASS — 66 lib + 15 smoke + 24 other = **105 passed** each. One intermittent local-HTTP smoke failure occurred on an earlier run only; the two final runs passed. |
| `cargo clippy --all-targets -- -D warnings` | PASS, 0 warnings |
| `cargo build --release` | PASS |
| fresh `tools/build.ps1` | PASS — new EXE and ZIP, hashes below |

Package: `dist\NovaPlayer-0.1.0.zip` SHA256
`5287BD44682E62624D945DA600804860539BBEA503248F8117C4AA3F7CEE80DE`;
`dist\NovaPlayer-0.1.0\nova-player.exe` SHA256
`4A4A7A845EACE4B52E383149C62BDC1EF0D92AD3CE5FCF1CD330134105367104`.
The stale EXE was replaced by the fresh release build.

## Live matrix (harness `tools/qa/nova-qa.ps1 -UserAuthorizesLiveGui`)

| Group | Native | mpv | Evidence |
|---|---|---|---|
| Calibration: launch, WM_NULL, menus, OSC play, playlist, settings, close | **PASS 7/7** | **PASS 7/7** | `tools/qa/shots/20261128-023631/`, `tools/qa/shots/20261128-024259/` |
| Settings suite: sections, engine, mpv path, sliders/flags, languages, appearance, Save, search, flag reset, text reset, choice, close | **PASS 12/12** (run at 01:53, before the floating-bar repaint; only open/nonblank re-verified after) | UNVERIFIED in final state | `tools/qa/shots/20261128-015354/` |
| Layout screenshots 1600x900, 1280x760, 1000x700, 640x400, maximized, fullscreen, settings, playlist | **CAPTURED** | baseline captured | `tools/qa/shots/probe-20261128-024029/` |
| Core / Menus / Osc / Playlist / Subtitles / Keyboard / Media / RightClick / Stress full matrix | NOT RUN in final state | NOT RUN | earlier Native-only partial evidence only |
| Manual drag/drop media + subtitle, native file/folder dialog selection, visual resume | MANUAL / UNVERIFIED | MANUAL / UNVERIFIED | helpers exist; no human selection performed |
| Corrupt-settings backup notice, missing-mpv path, EOF/keep-open, live close | UNVERIFIED | UNVERIFIED | code paths unchanged from prior pass |

Measured close latency: 382 ms (Native calibration), 385 ms (mpv calibration),
125–400 ms across observed runs; one transient 5.4 s timeout occurred in an
intermediate settings run and did not reproduce in final calibration.

## Defects found and fixed

1. **Blank settings panel (reproduced).** The close button used
   `Layout::right_to_left(Align::Center)`; egui expands the cross axis to the
   full panel height for centred horizontal layouts, so the parent cursor was
   advanced past the bottom and every settings widget was laid out off-screen.
   Changed to `Align::Min` (`src/app.rs`). Screenshot before:
   `tools/qa/shots/20261128-003503/003516-668-DISPLAY2-Native-settings.png`;
   after: `tools/qa/shots/20261128-004509/004523-014-DISPLAY2-Native-settings.png`.
2. **mpv option rows unreachable / under OSC (reproduced).** Chips wrapped to
   four rows, pushing the table below the visible area; the OSC also overlapped
   the lowest rows. Chips are now one horizontally scrollable row
   (`src/settings.rs`) and the settings panel has a 64 px bottom margin
   (`src/app.rs`). Option rows are now visible and interactive.
3. **Stale harness coordinate map.** The compact UI landed with 28/26 px
   titlebar/menubar and a 30 px single-row OSC, but the harness still used the
   old 92 px OSC and 460 px settings panel. Recalibrated from source constants
   and pixel measurements; added a 2 px DWM tolerance for maximized/fullscreen
   client rects and best-effort focus hand-back to the pre-run window.
4. **New floating OSC requirement (implemented).** Native now floats a rounded
   translucent pill over the video with **no canvas reserve** on show/hide;
   mpv keeps a **constant** slim band (60 px normal / 84 px error, derived from
   `theme.rs`) so its topmost overlay never covers the bar, and the mpv bar is
   always visible. Transport is centred, groups are separated, all buttons are
   26x26, sliders 16 px, time labels fixed 44 px monospace, with a subtle
   shadow and denser pill fill for readability over bright video.

## Alignment metrics (logical px, 96 DPI)

| Item | Value |
|---|---|
| Titlebar / menubar / panel margin | 28 / 26 / 6 |
| OSC pill | max content width 1100 (+20 padding), bottom gap 12, outer height 46 (66 with error) |
| Reserve (mpv only, constant) | 60 normal / 84 error |
| Control row / sliders / buttons | 30 / 16 / 26x26 (icon 14 pt) |
| Item gap / group gap | 4 / 12 |
| Transport group / right group width | 116 / 274 |
| Time labels | 44 px, monospace, fixed-width |
| Seek width @1600 / @640 | ~398 / ~114 (minimum enforced 56) |
| Transport centre vs pill centre | ~6 px @1600, ~24 px left @640 |

## Screenshot evidence

- Native 1600x900 / 1280x760 / 1000x700 / 640x400 / maximized / settings /
  playlist: `tools/qa/shots/probe-20261128-024029/`.
- Native calibration (baseline, menu, OSC, playlist, settings):
  `tools/qa/shots/20261128-023631/`.
- mpv calibration (floating bar above reserved band):
  `tools/qa/shots/20261128-024259/`.
- Settings render before/after fix: `tools/qa/shots/20261128-003503/` and
  `tools/qa/shots/20261128-004509/`.

## Honest residual risks

- The full automated matrix, 10x launch/close stress, rapid-input freeze suite,
  error junk-file/audio-only/EOF paths, missing-mpv path, corrupt-settings
  backup notice and manual drag/drop were **not** re-run after the final
  floating-OSC change. They are UNVERIFIED, not passing.
- Native close repeatedly logs ffmpeg `pcm_f32le` muxer errors during shutdown
  (nonfatal, observed in every native run). Not fixed.
- In an early ad-hoc probe (before harness-only input was adopted), a
  PowerShell scope bug sent two clicks with unset coordinates that landed on
  DISPLAY1. The probe was discarded; all later input went through the
  harness's DISPLAY2 bounds checks. No DISPLAY1 capture/inspection occurred.
- The repo is not a git worktree, so no commit could be created; source files
  are simply saved in place.
- The progress bar is translucent over video by design; sidecar subtitle text
  can still show faintly through it at some timestamps.

## URL / yt-dlp pass (added after handoff)

| Check | Status | Evidence |
|---|---|---|
| Settings round-trip + validation for `ytdlp_path`, cookies browser, `last_stream_height` | PASS (headless test) | `src/settings.rs` test `ytdlp_fields_round_trip_and_validate` |
| mpv URL argument partition: `--ytdl=yes` first, script/cookies/no-playlist next, exact `--ytdl-format`/`--vid=no` last, no URL or `--` | PASS (headless test) | `src/app.rs` test `url_mpv_args_partition_keeps_exact_selection_last_and_url_free` |
| Real metadata + quality prompt, mpv backend | PASS (live) | `tools/qa/shots/probe-url-Mpv-20261128-040610/040630-243-Mpv-quality-modal.png` — 2160/1440/1080/720/480/360/240/144p from the link |
| Real metadata + quality prompt, native backend | PASS (live) | `tools/qa/shots/probe-url-Native-20261128-040831/040851-281-Native-quality-modal.png` — only 360p progressive + Audio only |
| mpv playback, 144p short clip, gated Confirm | **PASS (frame + IPC)** | `tools/qa/shots/probe-confirm-min-20261128-171740/after.png` — rendered video, elapsed 0:03 of 0:19; `mpv-copy.log` shows `--ytdl=yes`, `--script-opts=ytdl_hook-ytdl_path=…`, `--ytdl-format=269+140`, `--` then the URL, first video frame and `playback restart complete`, no 403/errors |
| mpv IPC time progression (separate earlier run, 240p) | PASS | `tools/qa/shots/probe-url-verify-Mpv-20261128-165533/` — `path` = the URL, `core-idle` true→false, `vo-configured` false→true, `time-pos` 1.32→9.44, duration 213, audio aac/video vp9; this run was **not** bandwidth-policy compliant and is kept only as diagnostic history, not a final test |
| Native playback after Confirm, Cancel/Retry while fetching/resolving, audio-only playback, error-bar Retry | UNVERIFIED | not exercised live at low bitrate |
| URL dialog paste/Enter/Cancel/Esc | UNVERIFIED | not exercised live |
| Settings panel with the two new Backend rows | **PASS (render, recalibrated)** | `tools/qa/shots/20261128-181153/181206-836-DISPLAY2-Native-settings.png`; advanced option-row interaction remains UNVERIFIED after a foreground block |

### Black-screen root cause

The old `041250-944-Mpv-after-confirm.png` was captured ~28 s after confirming
but before mpv had loaded: the IPC log showed `core-idle=true`,
`vo-configured=false` and no `time-pos` at 8 s; by 16 s `core-idle=false`,
`vo-configured=true`, `time-pos=1.32`, and a real frame was visible by ~45 s.
The cause is **slow yt-dlp metadata (~4.4 s) plus network/buffer startup**, not
a broken URL path or wrong arguments. The corrected evidence waits for
buffering and confirms both a rendered frame and advancing time. No product
code change was needed for this defect; the earlier "playing state" claim from
title/duration alone is withdrawn.

Live URL probes used the harness DISPLAY2 gate before every input; all input
and captures logged client rects inside 2560,217..4480,1297. Config was
restored and final backend is `Mpv`. One later Settings rerun was safely
aborted because Microsoft Edge held foreground; the harness refused to steal
focus.

## Monochrome / Mica / frosted HUD pass

| Check | Status | Evidence |
|---|---|---|
| Monochrome palette, neutral selection, rounded 12px panels, circular play button, grayscaled URL/quality modal via theme | PASS (visual) | `tools/qa/shots/probe-20261128-180736/` (1600x900, 1280x760, 1000x700, 640x400, maximized, fullscreen) |
| Settings panel with new Backend rows, no blank panel | PASS (visual + harness case) | `tools/qa/shots/20261128-181153/181206-836-DISPLAY2-Native-settings.png`, `Native.CAL.SETTINGS`, `Native.SET.OPEN-SECTIONS` |
| Native HUD real blurred video-frame backdrop (32px box-downsampled, LINEAR upscaled, 148/255 dark fill, 150 ms throttle) | PASS (visual) | HUD in `tools/qa/shots/probe-20261128-200004/` shows softened video colors behind the controls; implementation in `src/app.rs::blurred_hud_image` |
| mpv HUD "acrylic" blur | **NOT IMPLEMENTED — approximation only** | mpv's video is a topmost child HWND eframe cannot sample; layered alpha, border, highlight and shadow only, over the DWM-Mica band. No true backdrop blur is claimed. |
| Fullscreen / 640px clipping and contrast | PASS (visual) | same screenshot set; no clipped controls observed, text remains light-on-dark |

## Regression review — fixes and evidence

| Item | Result | Evidence / notes |
|---|---|---|
| Settings panel invisible in `probe-20261128-180736/180750-033-settings.png` | **Harness/probe input issue, not app.** That probe sent `Ctrl+,` without foreground activation; the keystroke did not reach egui. The app panel is visible and populated via the gated gear click. | Native 1280: `tools/qa/shots/20261128-194533/194546-625-DISPLAY2-Native-settings.png`; Native 640: `tools/qa/shots/20261128-200324/200329-022-DISPLAY2-Native-subtitle-cue-on.png` (panel opened in same harness run); Native 1600 earlier: `tools/qa/shots/20261128-181153/181206-836-DISPLAY2-Native-settings.png`. `Native.CAL.SETTINGS` passed at 1280 and 640. mpv settings at final state UNVERIFIED: Edge held foreground and the harness refused to steal it. |
| Subtitle drawn under HUD | **Fixed.** Native cue bottom now uses the fixed HUD band (`osc_reserve`) so text stays above the pill without resizing video. | 1280: `tools/qa/shots/probe-20261128-200004/200008-448-compact-1280x760.png`; fullscreen: `.../200014-525-fullscreen.png`; 640: `tools/qa/shots/20261128-200324/200329-022-DISPLAY2-Native-subtitle-cue-on.png`. `Native.SUB.*` PASS at 640. mpv subtitles stay inside its overlay above its reserved band. |
| Blur too weak / near-opaque | **Fixed (native).** Downsample 48→32 px, HUD fill alpha 214→148, blurred-frame tint 58→128, stronger shadow/border/top highlight. | `tools/qa/shots/probe-20261128-200004/` over colorful testsrc; frosted band is visible while text stays readable. mpv remains an honest alpha-layer approximation. |
| Narrow 640 volume slider collapsed | **Fixed.** Below 820 px content width the slider is hidden; the mute icon opens a compact volume popup, transport stays centred and time labels fixed. | `tools/qa/shots/20261128-202029/202036-759-DISPLAY2-Native-volume-popup-from-mute.png`; `Native.OSC.MUTE`, `Native.OSC.VOLUME-SLIDER`, `Native.OSC.SPEED-DROPDOWN`, `Native.OSC.FULLSCREEN`, `Native.OSC.CC`, `Native.OSC.SEEK-SLIDER` PASS at 640. `Native.OSC.PREV-NEXT` hit target was intermittently flaky (one run passed, one missed); not a rendered-frame defect. |
| Quality modal polish | **Fixed.** Monochrome modal with `[x]`/`[ ]` radio markers and 6 px row spacing; choices still come only from real formats. | `tools/qa/shots/probe-url-Mpv-20261128-195636/195656-122-Mpv-quality-modal.png` (metadata only; no media streamed). |
| Fullscreen DISPLAY2 gate | Harness now gates on the **outer** window rect (full), because DWM reports the fullscreen client 1 px below the monitor. Input remains inside DISPLAY2; captures are still clipped. | `Native.OSC.FULLSCREEN` PASS at 640; probe fullscreen capture at `probe-20261128-200004/200014-525-fullscreen.png`. |

Headless after these fixes: `cargo test` ×2 PASS (105 each), `cargo clippy --all-targets -- -D warnings` PASS, `cargo build --release` PASS, fresh `tools/build.ps1` PASS with the hashes at the top.

Residual: mpv settings at final state and mpv subtitle/HUD interaction were not
re-verified because Edge held foreground; native low-bitrate URL Confirm,
Cancel/Retry while fetching/resolving, and native audio-only playback also stay
UNVERIFIED from the earlier pass. mpv has no true backdrop blur.

## Final main-tree recovery (current push state)

A CI gate found an in-flight signature break (`settings::show` 4 args vs a
3-arg call) and formatting drift. Fixed: the settings panel now renders its
heading and close button together via `settings::show(ui, &mut settings,
&mut settings_ui, &mut show_settings)`; the floating HUD takes the reserved
side-panel width and is clamped/centred inside the unobstructed video area.
`cargo fmt --all` was run to clear the gate; formatting-only changes also
landed in `src/mpv_options.rs` and `tests/smoke.rs` (no semantic edits to
mpv-scripts/test logic).

- `cargo fmt --all -- --check`: PASS
- `cargo check --all-targets`: PASS
- `cargo test` ×2: PASS — 86 lib + 9 bin + 17 smoke + 32 other = **144 passed** each
- `cargo clippy --all-targets -- -D warnings`: PASS
- `cargo build --release`: PASS
- fresh `tools/build.ps1`: PASS; hashes at the top of this report

No GUI testing was run after this final recovery, so the responsive settings
rows and side-panel HUD clamp are **code-complete but not visually verified**
in the final tree; the earlier screenshots remain evidence for the prior
state. `app.rs` and `settings.rs` are free for the mpv-scripts workstream.

## UI overhaul — worktree branch `agent/feat-ui-popout` (2026-11-29)

Branch-tip commit on `agent/feat-ui-popout` (reported in the handoff message).
Worktree-only; no GUI was launched and no screenshots were captured, so
**every visual claim below is unverified**.

Implemented:

| Defect | Change | Static evidence |
|---|---|---|
| Tiny/ugly titlebar, cut-off icon, wrong corners | 40 px bar; real 20×20 `nova.rgba` texture with rounded corners; 14 pt Segoe UI Semibold ellipsizing title + subdued 13 pt app name; 36×30 framed buttons with tooltips/red close hover; 7 px top / 8 px right padding; DWM `DWMWCP_ROUND` | `theme::{TITLEBAR_H, TITLEBAR_BUTTON_*, TITLEBAR_PAD_*}`; `win32::apply_window_chrome`; `titlebar_geometry_leaves_room_for_edge_grips` test |
| Settings was a side panel | Full-window modal pop-out sheet with dim backdrop, fixed header/close, scrollable body (Backend, Playback, Appearance, mpv Lua scripts, 754 mpv options, Save); mpv overlay hidden while open | `NovaPlayer::draw_settings_popout`, `settings::header`; no `Panel::right("settings")` remains |
| Blur broken | Native: 48 px area downsample + two separable 7-tap box passes, 220/255 tint over 112/255 fill, invalidated on seek/open. mpv: honest acrylic approximation, **not** true backdrop blur (no Lua `screenshot-raw` bridge — needs unverified Z-order flip) | `blurred_hud_image` + `native_hud_blur_is_heavy_and_opaque` test; `docs/DESIGN.md` "Honest blur boundary" |
| Resizing broken | Restore `WS_THICKFRAME` each non-fullscreen frame (winit strips it for frameless windows); eight 7 px edge/corner grips send `ViewportCommand::BeginResize` with resize cursors; min 640×400, no grips in fullscreen or over the pop-out | `win32::{apply_window_chrome, ensure_resizable}`, `NovaPlayer::draw_resize_handles` |

Headless results in this worktree:

| Command | Result |
|---|---|
| `cargo fmt --all -- --check` | PASS |
| `cargo check --all-targets` | PASS |
| `cargo test` run 1 and run 2 | PASS — 91 lib + 0 bin + 14 mpv_scripts + 1 runtime_tools + 17 smoke + 32 ytdlp = **155 passed** each |
| `cargo clippy --all-targets -- -D warnings` | PASS, 0 warnings |
| `cargo build --release` | PASS |

Not verified (no GUI, no DISPLAY2 capture, no mpv playback): actual font
rendering/ellipsis, DWM corner appearance, button hover colours, real mouse
drag resize (including after maximize/fullscreen transitions), mpv overlay
hide/restore timing, 640×400 and maximized pop-out layout, and perceived blur
strength on bright/dark frames. The `screenshot-raw` bridge remains an
unimplemented idea in `docs/MICA-BLUR-RESEARCH.md`; mpv blur is explicitly not
true backdrop blur. No new dependencies were added; no processes/windows were
launched, so none needed killing.

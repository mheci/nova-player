# Nova Player UI test matrix

> **Live GUI automation requires explicit authorization.** The 2026-11-27 calibration incident stole focus and mis-targeted DP1. User-authorized attempts on 2026-11-29 were additionally blocked by a topmost Edge Picture-in-Picture window holding foreground; no input was sent outside DISPLAY2.

**Display policy:** live evidence must come from non-primary `\\.\DISPLAY2` (AOC 27G42E), screen bounds `2560,217,1920x1080`, work area `y=217..1265`. DISPLAY1 must never be captured or clicked. Missing/changed DISPLAY2 or unobtainable Nova foreground is a hard stop.

## 2026-11-29 verification snapshot

| Area | Result | Evidence |
| --- | --- | --- |
| CI workflow (fmt/check/clippy/debug+release tests/release build) | **PASS** | GitHub Actions runs on `a9dc205`, `9b3cac3`, `76484b9`; Node 20 deprecation warnings only |
| Package workflow (portable zip) | **PASS** | GitHub Actions run `46208321114` |
| Installer workflow (bundled tools + Inno Setup compile) | **PASS** | GitHub Actions run `46209078370` |
| Local headless audit runner | **PASS** | `tools/qa/headless/logs/20261129-024929-855`: check/test ×2/clippy/release artifact/process leaks |
| Installer silent install | **PASS** | Per-user temp install, exit 0; 39 files, 631,974,737 bytes; app + FFmpeg/ffprobe/mpv/yt-dlp/licenses present after fixing component gating |
| Installer silent uninstall | **PASS** | Exit 0; install dir and HKCU uninstall key removed; `%APPDATA%\nova-player` preserved |
| Window geometry persistence | **PASS** | Real `Window Class` HWND moved to DISPLAY2, app closed, relaunched at `2880,361,4160,1121` |
| Real main HWND / chrome target | **PASS static + geometry** | Fixed: eframe raw handle exposed the internal 16×16 event window; app now discovers the visible `Window Class` top-level window |
| Window drag by mouse | **BLOCKED** | Topmost Edge PiP kept foreground; app could not be activated; no false pass |
| Edge/corner resize by mouse | **BLOCKED** | Same focus blocker |
| Settings pop-out visual check | **BLOCKED** | Same focus blocker; earlier headless/layout tests only |
| Solid HUD screenshot | **BLOCKED** | App exited during the focus-gated attempt; solid fill is code-complete and covered by headless constants/release build |
| URL/yt-dlp real-network playback | **PARTIAL** | Earlier 144p mpv prompt/playback evidence; native post-confirm/audio-only/cancel-retry remain unverified |
| Per-machine install, default-app dialogs, context menu, installed-EXE launch | **UNVERIFIED** | Requires disposable VM/human interaction |



**Harness:** `tools/qa/nova-qa.ps1` + `tools/qa/NovaQa.Native.cs`. See `tools/qa/README.md` for commands and safety behavior.

## Evidence status legend

| Status | Meaning |
|---|---|
| **PASS-LIVE** | Expected result observed in a cited live run |
| **FAIL-LIVE** | Expected result did not occur in a cited live run |
| **PARTIAL** | Some cases in the group ran; the group is not complete |
| **BLOCKED-FOCUS** | Latest rerun stopped because another foreground app could not be displaced safely |
| **NOT RUN** | Automated case exists but has no live evidence yet |
| **MANUAL** | Requires a human; helper command exists where noted |
| **HARNESS-FIX** | A earlier failure was caused by harness coordinates/input and the corrected case still needs rerun |

Evidence cited below:

- **Dry-run:** PowerShell 7 and Windows PowerShell 5.1 argument parsing/help path passed; no app/settings writes.
- **Build:** `cargo build` succeeded twice on 2026-11-27 after the final harness edits. No source was changed by this workstream.
- **Native Core:** all cases passed in `tools/qa/shots/20261127-202356/` (launch, minimize/restore, maximize/restore, titlebar double-click, clean close).
- **Native Calibration:** launch/WM_NULL/screenshot, menu input, OSC play, playlist and clean close passed in `tools/qa/shots/20261127-195136/`.
- **Native Menus:** 6 PASS / 4 FAIL in `tools/qa/shots/20261127-205327/`. Failures were followed by harness coordinate fixes; the corrected full menu suite has **not** been rerun because foreground focus became unavailable.
- **Settings render defect:** `tools/qa/shots/20261127-195136/195142-956-DISPLAY2-Native-settings.png` shows the settings panel frame/close button but no section/control content. The harness now asserts content is nonblank; that assertion still needs a live rerun.
- **Config restoration:** the 2026-11-27 20:53 menu run restored the original config directory and reported matching recursive SHA-256.
- **Latest live reruns:** attempts at 21:04, 21:08 and 21:10 on 2026-11-27 were blocked before input because a foreground game retained focus. Owned processes were cleaned up and config was restored; empty shot directories were removed.
- **Final preflight:** `tools/qa/reports/20261127-215403.md` is `BLOCKED` because another session had `nova-player.exe` PID 17292 open. The harness left it untouched and reported no new strays.
- **mpv backend / full All / stress:** no completed evidence from this workstream yet.

## 1. Launch, window and responsiveness

| ID | Control / check | Method and expected result | Current evidence |
|---|---|---|---|
| `CORE.LAUNCH` | Launch with media; PID/class/title lookup; rect/DPI; screenshot; WM_NULL | Start `nova-player.exe`, find visible `Nova Player*` window for PID, resize on DISPLAY2, responsive probe | **PASS-LIVE Native**; Mpv NOT RUN |
| `CORE.TITLE-MIN` | Titlebar minimize + restore | Click minimize; `IsIconic`; harness restore; responsive | **PASS-LIVE Native** |
| `CORE.TITLE-MAX-RESTORE` | Titlebar maximize + restore | Rect grows/shrinks; client remains on DISPLAY2; screenshots | **PASS-LIVE Native** |
| `CORE.TITLE-DOUBLECLICK` | Titlebar double-click | Double-click drag region toggles maximize twice | **PASS-LIVE Native** |
| `CORE.TITLE-CLOSE` | Titlebar close | Exit within 5 s; no stray app/mpv | **PASS-LIVE Native** |
| `KEY.ALT-F4` | OS close shortcut | Alt+F4; exit within 5 s; no strays | NOT RUN |
| `HARNESS.WM_NULL` | Responsiveness throughout | `SendMessageTimeout(WM_NULL)` after controls/right-clicks/stress | **PASS-LIVE Native calibration**; full matrix NOT RUN |
| `HARNESS.STRAYS` | Stray process detection | No unowned `nova-player.exe`/`mpv.exe`; only owned trees killed | **PASS-LIVE Native**; mpv NOT RUN |
| `HARNESS.CONFIG` | Config/resume backup + restore | Recursive copy, restore in `finally`, SHA-256 equality | **PASS-LIVE Native** |
| `HARNESS.MONITOR` | DISPLAY2-only policy | Enumerate screens, exact bounds, no primary fallback, bounds-checked input/crops | **PASS-LIVE** in all completed runs |

## 2. Menus

| ID | Control | Method and expected result | Current evidence |
|---|---|---|---|
| `MENU.MEDIA-OPEN-FILE` | Media > Open File | Native dialog appears; harness detects/closes it; selection is manual | **HARNESS-FIX** (dialog opening failed before row-coordinate correction); rerun blocked |
| `MENU.MEDIA-OPEN-FOLDER` | Media > Open Folder | Native folder dialog appears; harness detects/closes it | **HARNESS-FIX**; rerun blocked |
| `MENU.MEDIA-QUIT` | Media > Quit | Process exits within 5 s; no strays | **PASS-LIVE Native** in 20:53 run |
| `MENU.PLAYBACK-PAUSE-PLAY` | Playback > Pause / Play | Menu item toggles transport icon | **PASS-LIVE Native** in 20:53 run |
| `MENU.PLAYBACK-STOP` | Playback > Stop | Seek/time and transport reset | **HARNESS-FIX**; deterministic nonzero-position assertion added; rerun blocked |
| `MENU.PLAYBACK-NEXT-PREV` | Playback > Next / Previous | Title changes to other playlist item and back | **PASS-LIVE Native** in 20:53 run |
| `MENU.PLAYBACK-SPEED` | Speed ×1.1 / ÷1.1 / normal | Persisted speed `1.1 -> 1.0 -> 1.0` | **PASS-LIVE Native** in 20:53 run |
| `MENU.VIEW-FULLSCREEN` | View > Fullscreen | Rect changes on DISPLAY2; Escape restores | **HARNESS-FIX** (popup item x-coordinate corrected); rerun blocked |
| `MENU.VIEW-PLAYLIST-SETTINGS` | View > Playlist / Settings checkboxes | Right panel image changes; toggles close | Earlier PASS was weak; stronger image assertions added, **NOT RUN** |
| `MENU.SETTINGS-ALL` | Settings > All settings | Right panel image changes; responsive | Earlier PASS was weak; stronger image assertion added, **NOT RUN** |

## 3. On-screen controls (OSC)

| ID | Control | Method and expected result | Current evidence |
|---|---|---|---|
| `OSC.PREV-NEXT` | Previous / Next buttons | Title changes to other playlist item | NOT RUN |
| `OSC.PLAY-PAUSE` | Play/pause button | Transport icon changes twice | **PASS-LIVE Native calibration** (single toggle) |
| `OSC.STOP` | Stop button | Nonzero seek/time resets; transport pauses | NOT RUN |
| `OSC.MUTE` | Mute button | Persisted `muted` toggles false/true/false | NOT RUN |
| `OSC.VOLUME-SLIDER` | Volume slider | Drag; persisted volume approximately `0.70` | NOT RUN |
| `OSC.SPEED-DROPDOWN` | Speed dropdown | Select `2x`; persisted speed `2.0` | NOT RUN |
| `OSC.FULLSCREEN` | Fullscreen button | Rect changes; Escape restores | NOT RUN |
| `OSC.CC` | CC button | Persisted subtitle visibility toggles | NOT RUN |
| `OSC.PLAYLIST-SETTINGS` | Playlist / Settings buttons | Panels open; screenshots; responsive | Settings button hit-target **PASS-LIVE Native calibration**; playlist button NOT RUN |
| `OSC.SEEK-SLIDER` | Seek slider | Drag to midpoint; displayed time region changes | NOT RUN |

## 4. Playlist

| ID | Control | Method and expected result | Current evidence |
|---|---|---|---|
| `PLAYLIST.OPEN` | Playlist panel (L / OSC / View) | Two command-line items listed | **PASS-LIVE Native calibration** via L |
| `PLAYLIST.ADD-DIALOG` | Add button | Native file dialog appears; harness closes it | NOT RUN; selection MANUAL |
| `PLAYLIST.SELECT` | Row selection | Row 2 changes title; row 1 changes it back | NOT RUN |
| `PLAYLIST.REMOVE` | Per-row remove buttons | Rows disappear; empty list responsive | NOT RUN |

## 5. Settings

| ID | Control / section | Method and expected result | Current evidence |
|---|---|---|---|
| `SET.OPEN-SECTIONS` | Settings panel; Backend / Playback / Appearance | Panel content is nonblank, screenshot, responsive | **FAIL-LIVE render observation**; nonblank assertion added, rerun blocked |
| `SET.ENGINE-CHOICE` | Backend engine combo | Combo opens; another backend selectable | NOT RUN |
| `SET.MPV-PATH-TEXT` | mpv.exe text field | Clear/type known mpv path | NOT RUN |
| `SET.PLAYBACK-SLIDERS-FLAGS` | Volume / Speed / Subtitle size sliders; Muted / hwdec / loop / remember / subtitles flags | Drag/click; live state responsive; persisted on Save | NOT RUN |
| `SET.LANGUAGE-TEXT` | Preferred audio/subtitle text | Clear/type `eng` | NOT RUN |
| `SET.APPEARANCE` | Mica / transparent / always-on-top; OSC auto-hide | Click/drag; always-on-top toggled back | NOT RUN |
| `SET.SEARCH-NOMATCH` | Advanced search | Search nonexistent option; no-match view; responsive | NOT RUN |
| `SET.MPV-FLAG-RESET` | Flag option (`gamma-auto`) + reset | Toggle auto-saves `yes`; reset removes key | NOT RUN |
| `SET.MPV-TEXT-RESET` | Text option (`audio-device`) + reset | Type auto-saves; reset removes key | NOT RUN |
| `SET.MPV-CHOICE` | Choice option (`hwdec`) | Combo selection auto-saves | NOT RUN |
| `SET.SAVE` | Save settings | Native text/slider/flag edits persisted | NOT RUN |
| `SET.CLOSE` | Close / Escape / app close | Responsive and clean exit | NOT RUN |

The generated mpv table contains thousands of options. The matrix covers every **interaction type**, search/filtering and representative rows, not every generated option individually.

## 6. Subtitles / CC / media

| ID | Control | Method and expected result | Current evidence |
|---|---|---|---|
| `SUB.SIDECAR-CUE` | Sidecar subtitle load | `nova-long.srt`; seek to 2 s; cue screenshot | NOT RUN |
| `SUB.CC-TOGGLE` | CC hide/show | Paused video/subtitle crop changes; persisted flag | NOT RUN |
| `MEDIA.ERROR-DISMISS` | Invalid media error | Red error bar; dismiss clears it; responsive | NOT RUN |
| `MEDIA.AUDIO-ONLY` | Audio-only canvas | `nova-audio.mp3`; accent/audio canvas; responsive | NOT RUN |
| `MEDIA.RESUME-PERSIST` | Resume write | Seek 50%, pause/close; resume point ≥9.5 s | NOT RUN |
| `MEDIA.RESUME-RELAUNCH` | Resume read | Relaunch with saved QA settings; responsive | NOT RUN; exact numeric position **MANUAL** visual check |

## 7. Keyboard shortcuts

| ID | Keys | Expected result | Current evidence |
|---|---|---|---|
| `KEY.SPACE-P-K` | Space, P, K | Each toggles pause/play | NOT RUN |
| `KEY.SEEK-ARROWS` | Left, Right | Seek −5 s / +5 s | NOT RUN |
| `KEY.SEEK-ARROWS` | Shift+Left, Shift+Right | Seek −1 s / +1 s | NOT RUN |
| `KEY.SEEK-ARROWS` | Ctrl+Left, Ctrl+Right | Seek −60 s / +60 s | NOT RUN |
| `KEY.VOLUME` | Up, Down | Volume +5% / −5% | NOT RUN |
| `KEY.VOLUME` | Num0, Num9 | Volume +5% / −5% | NOT RUN |
| `KEY.VOLUME` | `=`, `-` | Volume +5% / −5% | NOT RUN |
| `KEY.MUTE` | M | Toggle mute | NOT RUN |
| `KEY.FULLSCREEN-F-F11-ESC` | F, F11, Escape | Enter/exit fullscreen on DISPLAY2 | NOT RUN |
| `KEY.PAGE-NEXT-PREV` | PageDown, PageUp | Next/previous playlist item | NOT RUN |
| `KEY.STOP` | S | Stop/reset/pause | NOT RUN |
| `KEY.QUIT` | Q | Exit within 5 s; no strays | NOT RUN |
| `KEY.SPEED` | `[`, `]`, `\` | Speed down/up/reset; persisted | NOT RUN |
| `KEY.CTRL-O` | Ctrl+O | Native file dialog appears; harness closes it | NOT RUN; selection MANUAL |
| `KEY.PLAYLIST-SETTINGS` | L, Ctrl+`,`, Escape | Playlist/settings toggle; Escape closes settings | NOT RUN |
| `KEY.PERCENT-1-9` | Num1 … Num9 | Seek to 10% … 90%; responsive | NOT RUN |
| `KEY.ALT-F4` | Alt+F4 | Exit within 5 s; no strays | NOT RUN |

## 8. Stress, right-click and backend coverage

| ID | Control | Method and expected result | Current evidence |
|---|---|---|---|
| `RIGHTCLICK.REPEATED` | Repeated right-click | 20 right-clicks on video/OSC; WM_NULL every 5; no crash/hang | NOT RUN |
| `RIGHTCLICK.CLOSE` | Close after right-click | Exit within 5 s; no strays | NOT RUN |
| `STRESS.01` … `STRESS.10` | 10x launch/close | Each cycle: launch, right-click, WM_NULL, titlebar close <5 s, no strays | NOT RUN |
| `BACKEND.NATIVE` | Temp settings `backend=Native` | All applicable suites | **PARTIAL** (Core/Calibration/Menu evidence above) |
| `BACKEND.MPV` | Temp settings `backend=Mpv`, mpv path set | All applicable suites; detect child mpv | **NOT RUN** |
| `BACKEND.AUTO` | Temp settings `backend=Auto` | Optional auto-resolution run | **NOT RUN** |

## 9. Manual / not safely automatable

| ID | Item | Helper / reason | Current evidence |
|---|---|---|---|
| `MANUAL.DRAG-MEDIA` | Drag media file/folder onto Nova | `-Command Manual-Drag -Media <path>`; real OLE drag/drop is not synthesized | **MANUAL** |
| `MANUAL.DRAG-SUBTITLE` | Drag `.srt`/`.vtt` onto playing video | `Manual-Drag`; cue appearance needs human confirmation | **MANUAL** |
| `MANUAL.FILE-DIALOG` | Select files in Open File / playlist Add | `-Command Manual-Dialog`; native dialog selection is manual | **MANUAL** |
| `MANUAL.FOLDER-DIALOG` | Select folder in Open Folder | Media > Open Folder; native folder selection is manual | **MANUAL** |
| `MANUAL.RESUME-VISUAL` | Confirm exact resumed time | Automated persistence/relaunch screenshot; numeric on-screen time needs visual review | **MANUAL** |

## Delivery status

**LIVE GUI AUTOMATION IS SUSPENDED after a focus-theft/wrong-display incident.** The user explicitly stopped all live testing. A final headless process check found no `nova-player.exe` or `mpv.exe` processes; no unowned process was killed.

The harness files, README, dry-run path and exact matrix remain as a deliverable. `Run`, `Manual-Drag`, and `Manual-Dialog` now refuse to proceed without `-UserAuthorizesLiveGui`; that switch must only be supplied by the user after reviewing the incident. No further live run was attempted after the stop order.

Before suspension, Native Core and calibration had passed; a settings-content render defect and partial menu evidence were recorded. The corrected remaining suites, mpv backend and stress matrix still need explicit user authorization and a live run with DISPLAY2 available and Nova able to take foreground. Until then, do not retry GUI automation or use another display as a fallback.

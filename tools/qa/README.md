# Nova Player Windows UI QA harness

> **LIVE GUI AUTOMATION IS SUSPENDED — DO NOT RUN IT.**
>
> A calibration run stole mouse focus and mis-targeted DP1. The user has explicitly stopped all live UI automation. Do not launch Nova, inject mouse/keyboard input, move windows, enumerate displays for testing, or capture screenshots.
>
> Live commands are retained only as a deliverable. They now require `-UserAuthorizesLiveGui` and must only be run by the user explicitly after reviewing this incident and approving a new live run. Until then, only headless file inspection and PowerShell syntax checks are allowed.

Black-box UI automation for Nova Player. It uses only Windows PowerShell, built-in .NET (`System.Drawing`, `System.Windows.Forms`) and User32/GDI P/Invoke. It adds no Rust dependencies and does not modify `src/`, `Cargo.toml`, `tests/smoke.rs`, or product docs.

## Mandatory display policy (intended; live testing suspended)

**Only `\\.\DISPLAY2` (AOC 27G42E) may be used. Never capture or click primary `\\.\DISPLAY1`.** This policy was violated in the reported incident, which is why live automation is suspended.

The harness enumerates `[System.Windows.Forms.Screen]::AllScreens`, selects the non-primary AOC automatically, and accepts `-Monitor DISPLAY2` as an override. It requires screen bounds `x=2560, y=217, width=1920, height=1080` and records the work area (`y=217..1265` on the current machine). If DISPLAY2 is missing, locked, changed, primary, or has different bounds, the run stops with `BLOCKED`; there is no primary fallback.

- The app is centered inside DISPLAY2's work area at up to `1600x900`.
- Synthetic cursor targets are checked against DISPLAY2 before every click, right-click, drag and wheel event.
- Screenshots are cropped to the intersection of the app client area and DISPLAY2. DWM shadow pixels outside the display are never captured.
- Foreground activation is verified before input. If another application (for example a fullscreen game) keeps foreground, the harness stops rather than sending input to it.
- Maximized/fullscreen client rectangles are validated on DISPLAY2. The report records monitor name, screen/work-area bounds, timestamp, window rectangle and screenshot dimensions.

Do not disturb other applications, displays, or user focus to run this harness while it is suspended.

## Quick start (SUSPENDED)

**Do not execute the live commands below without explicit user authorization.** The `-UserAuthorizesLiveGui` switch is a safety gate, not permission granted by this document.

```powershell
# Help and safe environment check
pwsh -NoProfile -ExecutionPolicy Bypass -File tools/qa/nova-qa.ps1 -Command Help
pwsh -NoProfile -ExecutionPolicy Bypass -File tools/qa/nova-qa.ps1 -Command Preflight

# Parse arguments and print the plan; no build, launch, screenshots or settings writes
pwsh -NoProfile -ExecutionPolicy Bypass -File tools/qa/nova-qa.ps1 `
  -Command DryRun -Suite All -Backend Both

# Full matrix: native, then mpv; 10 launch/close stress cycles per backend
pwsh -NoProfile -ExecutionPolicy Bypass -File tools/qa/nova-qa.ps1 `
  -Command Run -Suite All -Backend Both -UserAuthorizesLiveGui

# One suite/backend
pwsh -NoProfile -ExecutionPolicy Bypass -File tools/qa/nova-qa.ps1 `
  -Command Run -Suite Osc -Backend Native -SkipBuild -UserAuthorizesLiveGui
pwsh -NoProfile -ExecutionPolicy Bypass -File tools/qa/nova-qa.ps1 `
  -Command Run -Suite Settings -Backend Mpv -Configuration Release -UserAuthorizesLiveGui
```

Windows PowerShell 5.1 also works:

```powershell
powershell.exe -NoProfile -ExecutionPolicy Bypass -File tools/qa/nova-qa.ps1 `
  -Command DryRun -Suite Core -Backend Native
```

### Parameters

| Parameter | Values / meaning |
|---|---|
| `-Command` | `Help`, `Preflight`, `DryRun`, `Run`, `Manual-Drag`, `Manual-Dialog`, `Cleanup` |
| `-Suite` | `Calibration`, `Core`, `Menus`, `Osc`, `Playlist`, `Settings`, `Subtitles`, `Keyboard`, `Media`, `RightClick`, `Stress`, `DragDrop`, `All` |
| `-Backend` | `Both`, `Native`, `Mpv`, `Auto`; temp settings select the backend |
| `-Configuration` | `Debug` (default) or `Release` |
| `-Exe` | Optional explicit executable; default `target/<configuration>/nova-player.exe` |
| `-Media` | Optional primary media; default `C:\Users\ash\AppData\Local\Temp\nova-long.mp4` |
| `-Monitor` | Optional `DISPLAY2`; automatic non-primary AOC selection is preferred |
| `-LaunchStress` | Launch/close cycles, default `10` |
| `-RightClickCount` | Repeated right-clicks, default `20` |
| `-ManualTimeout` | Interactive manual-helper timeout in seconds, default `300` |
| `-WindowWidth`, `-WindowHeight` | Initial window size for live runs (default 1600x900; must fit DISPLAY2) |
| `-SkipBuild` | Use the existing executable; otherwise `cargo build` is attempted twice on failure |
| `-UserAuthorizesLiveGui` | Mandatory safety gate for `Run`, `Manual-Drag`, and `Manual-Dialog`; currently suspended pending explicit user approval |

`All` runs Core, Menus, Osc, Playlist, Settings, Subtitles, Keyboard, Media, RightClick and Stress for each selected backend, then adds manual matrix rows.

## What is automated

- Launch by executable path with media arguments; locate the visible top-level Nova window by PID, class and `Nova Player*` title; record outer/client rectangles and DPI.
- `System.Drawing.CopyFromScreen` PNG evidence, cropped region comparisons and theme-color checks.
- User32 `SetCursorPos` + `mouse_event` clicks/right-clicks/double-clicks/drags/wheel; `SendInput` virtual keys, modifiers, Unicode text and Alt+F4.
- `SendMessageTimeout(WM_NULL)` responsiveness probes and close-latency measurement.
- Titlebar minimize/maximize/restore/double-click/close; all menu entries; every OSC control; seek/volume/speed; playlist select/remove/add-dialog; settings sections and representative choice/flag/text/reset/save controls; subtitles/CC; keyboard bindings; invalid media; audio-only; resume persistence; repeated right-click; 10x launch/close stress.
- Native and mpv backend selection through a temporary `%APPDATA%\nova-player\settings.json`.
- Stray-process checks for `nova-player.exe` and `mpv.exe`, including tracked descendants.

The advanced mpv table has thousands of generated options. The harness tests the table's **control types and filtering behavior** (search, section choice, combo, flag, text, per-row reset, save), not every generated option row individually. See `TEST-MATRIX.md`.

## Safety and restoration

A live run refuses to start if any `nova-player` or `mpv` process already exists. It never kills an unowned process. Before **every** click, right-click, drag, wheel, key, combo, text input or screenshot, the harness resolves the current app **outer** window rectangle and requires `x≥2560, y≥217, right≤4480, bottom≤1297`; it logs `[DISPLAY2-GATE] … OK` and aborts on mismatch. Gating on the outer rect allows fullscreen, where DWM reports the client 1 px below the monitor; screenshots are still clipped to DISPLAY2. Narrow HUD cases (<820 px content) exercise the volume popup rather than the wide slider. At the end of a run it makes a best-effort attempt to hand focus back to the window that was foreground before the run; the cursor is not moved back, so an out-of-monitor restoration cannot occur.

Before writing QA settings, the harness copies the complete `%APPDATA%\nova-player` directory to `tools/qa/state/<run>/original-config`. A `finally` block:

1. closes owned native dialogs;
2. closes every process it launched and kills only owned descendants on timeout;
3. restores the original config directory (or removes the QA directory if none existed);
4. compares a recursive SHA-256 manifest of the restored config with the original;
5. writes the report even after a failure.

Do not run another Nova/mpv instance while a live QA run is active. If restoration fails, the report includes the recovery-copy path and exits nonzero.

## Manual helpers

Native file/folder selection and real OLE drag/drop are intentionally not guessed with blind keystrokes.

```powershell
# Drag any media file/folder onto Nova, then type PASS or FAIL in this terminal
pwsh -NoProfile -ExecutionPolicy Bypass -File tools/qa/nova-qa.ps1 `
  -Command Manual-Drag -Media C:\Users\ash\AppData\Local\Temp\nova-demo.mp4 -UserAuthorizesLiveGui

# Open Media > Open File, select media manually, then type PASS or FAIL
pwsh -NoProfile -ExecutionPolicy Bypass -File tools/qa/nova-qa.ps1 `
  -Command Manual-Dialog -Media C:\Users\ash\AppData\Local\Temp\nova-demo.mp4 -UserAuthorizesLiveGui
```

For subtitle drag/drop, pass the `.srt`/`.vtt` file to `Manual-Drag` while video is playing. The helper captures before/after shots and closes any remaining owned dialog. Interactive terminal input is required for the timeout; redirected stdin cannot be timed out portably.

## Outputs and exit codes

- `tools/qa/report.md` — summary, environment, build/cleanup/config-restoration evidence and per-case results.
- `tools/qa/reports/<timestamp>.md|json` - immutable per-run archive of the same evidence. This directory is generated locally and ignored by git; commit only the summary (`QA-REPORT.md`) and matrix when evidence must be retained.
- `tools/qa/run.json` — machine-readable results, screenshot paths, monitor/window metadata and config hashes.
- `tools/qa/shots/<timestamp>/` — PNGs named with timestamp, `DISPLAY2`, backend and case label.
- `tools/qa/state/<timestamp>/` — temporary config backup; removed after verified restoration.

Exit codes: `0` all executed cases passed (manual rows do not fail the run); `1` failure/cleanup/restoration problem; `2` blocked preflight/monitor/build/live prerequisite.

## Troubleshooting

- **`PREFLIGHT.MONITOR` blocked:** DISPLAY2 is unavailable or its bounds changed. Reconnect/unlock the AOC; do not fall back to DISPLAY1.
- **Focus theft / wrong display:** live testing is suspended. Do not retry, steal focus back, or fall back to another display. Only the user may explicitly re-authorize a new live run after the targeting/focus design is reviewed.
- **`nova-player is already running` / `mpv is already running`:** close those processes first. The harness will not kill someone else's player.
- **Build blocked:** the harness retries `cargo build` twice and records both outputs. It never edits source to make a build pass. Use `-SkipBuild` only with a known-good executable.
- **Coordinate drift after a UI change:** run `-Suite Calibration -Backend Native`, inspect `shots/`, then update the logical layout map in `nova-qa.ps1`. Coordinates are relative to the client area and scaled by the window DPI.

## Current evidence

**Live GUI automation is suspended.** No further live run, display test, input injection, window movement, or screenshot capture is permitted unless the user explicitly re-authorizes it. The generated `report.md` is authoritative for the most recent invocation. `TEST-MATRIX.md` records the exact planned matrix and the evidence available before suspension. A blocked run does not imply a product pass; unrun cases stay `BLOCKED`/`NOT RUN` in the matrix.

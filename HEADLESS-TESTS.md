# Headless tests

`tools/qa/headless/Run-Headless.ps1` runs Nova Player's build and test checks without opening a window. It does not run `tools/qa/nova-qa.ps1`, enumerate displays, inject input, capture screenshots, or launch Nova Player, mpv, or yt-dlp.

## Requirements

- Windows with PowerShell 7 or Windows PowerShell 5.1.
- `cargo` and `rustc` on `PATH`.
- `ffmpeg` and `ffprobe` on `PATH`. The suite generates and probes its own short fixture, so a missing FFmpeg install cannot silently reduce coverage.
- A complete local Cargo cache. Cargo runs with `CARGO_NET_OFFLINE=true` and cannot download dependencies.
- No administrator rights.

`mpv` and `yt-dlp` are optional. The suite records the first path it finds using `NOVA_MPV`/`NOVA_YTDLP`, the release folder, common install folders, and `PATH`. It does not execute either tool. Their absence does not fail this native/headless suite.

## Run

From the repository root:

```powershell
pwsh -NoProfile -ExecutionPolicy Bypass -File tools/qa/headless/Run-Headless.ps1
```

Windows PowerShell 5.1:

```powershell
powershell.exe -NoProfile -ExecutionPolicy Bypass -File tools/qa/headless/Run-Headless.ps1
```

The script runs these commands in order:

1. `cargo check --all-targets`
2. `cargo test`
3. `cargo test`
4. `cargo clippy --all-targets -- -D warnings`
5. `cargo build --release`

Each Cargo attempt has a 600-second timeout by default. A timed-out attempt stops only its revalidated, owned process tree, then retries after three seconds. Other nonzero exits are not retried.

```powershell
# Override the timeout and retry count for CI.
pwsh -NoProfile -ExecutionPolicy Bypass -File tools/qa/headless/Run-Headless.ps1 `
  -CargoTimeoutSeconds 900 -CargoAttempts 2
```

Run the built-in assertions without building:

```powershell
pwsh -NoProfile -ExecutionPolicy Bypass -File tools/qa/headless/Run-Headless.ps1 -SelfTest
powershell.exe -NoProfile -ExecutionPolicy Bypass -File tools/qa/headless/Run-Headless.ps1 -SelfTest
```

## Outputs

Every run writes a new folder under `tools/qa/headless/logs/<timestamp>/`:

- `summary.md`: pass/fail table, failures, tool paths, release hash, and process-check counts.
- `results.json`: machine-readable results, per-attempt durations and exit codes, environment, release data, and process checks.
- `environment.json`: PowerShell, OS, Cargo settings, and discovered tool paths.
- `*.log`: captured stdout/stderr, command, duration, timeout state, and exit code. Cargo retries have one log per attempt.
- `process-baseline.json`, `process-checks.json`, `process-after.json`: watched-process evidence.
- `media-generate.log`, `media-probe.log`: local fixture generation and validation.

The fixture is a one-second, 64x48, 10 fps FFmpeg `testsrc` MP4. It is created under the system temp directory only if missing, exposed to child commands as `NOVA_HEADLESS_TEST_MEDIA`, and removed with the suite-owned temp directory. The current Rust tests also generate their own short media. Their HTTP tests bind only to `127.0.0.1`.

The release check records `target/release/nova-player.exe`, its byte size, SHA256, and `MZ` header. Nova Player currently has no command-line help mode. `src/main.rs` treats arguments as media paths or URLs and then opens the GUI, so the script skips `--help` rather than launching a window.

## Process safety

The suite watches `nova-player.exe`, `mpv.exe`, `ffmpeg.exe`, `ffprobe.exe`, and `yt-dlp.exe`.

- Processes present before the run are recorded and excluded.
- A remaining process fails the leak check only if the suite observed it in a process tree it invoked.
- New processes that cannot be tied to an invoked tree are recorded as unowned exclusions. They are not killed.
- A Cargo timeout stops only the owned tree, deepest process first, after checking each PID and creation time again.
- A final owned leak is stopped only after the same identity recheck. The run still fails.
- No process name alone is enough to kill anything. No admin APIs or User32 calls are used.

## Exit codes

- `0`: all required checks passed. Optional path discovery and the unsafe help check may be skipped.
- `1`: a required check failed, a Cargo command failed, a leak remained, process tracking failed, or report generation failed.

A recovered Cargo timeout is recorded in the attempt list. The step passes only if a later attempt exits zero and no owned process remains.

## Limits

- The suite needs cached crates. Offline dependency resolution fails instead of using the network.
- Current tests use generated media and loopback HTTP. The script does not firewall future tests that might access external services.
- The mpv backend, remote yt-dlp metadata, GUI behavior, Mica, display output, and audio-device behavior are not verified here.
- Process ownership is based on trees observed while commands run. A process started and detached between observations is excluded as unowned rather than guessed at and killed.

## Syntax checks

The script uses the PowerShell parser available in both hosts:

```powershell
pwsh -NoProfile -Command '$tokens=$null; $errors=$null; [System.Management.Automation.Language.Parser]::ParseFile((Resolve-Path tools/qa/headless/Run-Headless.ps1), [ref]$tokens, [ref]$errors) > $null; if ($errors.Count) { $errors; exit 1 }; "PowerShell 7 parse: PASS"'
powershell.exe -NoProfile -Command '$tokens=$null; $errors=$null; [System.Management.Automation.Language.Parser]::ParseFile((Resolve-Path tools/qa/headless/Run-Headless.ps1), [ref]$tokens, [ref]$errors) > $null; if ($errors.Count) { $errors; exit 1 }; "PowerShell 5.1 parse: PASS"'
```

## Current results

Authoritative run: `tools/qa/headless/logs/20261128-212000-599/`.

- PowerShell 7 parser: PASS.
- Windows PowerShell 5.1 parser: PASS.
- Built-in self-test under PowerShell 7: PASS.
- Built-in self-test under Windows PowerShell 5.1: PASS.
- Combined parser and self-test log: `tools/qa/headless/logs/syntax-20261128-212203-742.log`.
- Full suite under PowerShell 7.7.0: FAIL, exit code 1.
- Cargo 1.100.0 and rustc 1.100.0: found.
- FFmpeg fixture generation and ffprobe validation: PASS.
- mpv and yt-dlp: found at the paths recorded in `environment.json`; neither was executed.
- Cargo timeout retries: none. Every Cargo step failed on compilation with exit code 101.

| Step | Exit | Seconds |
|---|---:|---:|
| `cargo check --all-targets` | 101 | 46.788 |
| `cargo test` (first) | 101 | 2.613 |
| `cargo test` (second) | 101 | 2.510 |
| `cargo clippy --all-targets -- -D warnings` | 101 | 2.386 |
| `cargo build --release` | 101 | 2.234 |

The compiler reported missing `focus_pending` fields and patterns in `src/url_ui.rs`, a temporary borrow in `src/probe.rs:313`, and related `E0432`, `E0061`, `E0027`, and `E0282` errors. Compilation failed before tests ran. This workstream did not edit `src/` or those product errors.

All six process checks reported zero watched processes and zero leaks. The release artifact check was skipped because the release build failed, so no new executable hash was produced. `summary.md` and `results.json` contain the captured evidence and full log paths.

Two earlier log folders remain from harness bring-up. They exposed script path bugs that were fixed before the authoritative run and are not product verdicts.

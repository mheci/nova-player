# Continuous integration

Nova Player is Windows-only (`src/lib.rs` is `#![cfg(windows)]`), so every job runs on
`windows-latest`. There are two workflows:

| Workflow | Trigger | Purpose |
| --- | --- | --- |
| `.github/workflows/ci.yml` | push to `main`/`master`, pull request, manual | Gate every change and produce an unsigned EXE artifact |
| `.github/workflows/package.yml` | manual only (`workflow_dispatch`) | Run the existing `tools/build.ps1` and upload the release ZIP |

Both use `permissions: contents: read` (no write scopes), cancel superseded runs via
`concurrency` + `cancel-in-progress`, and set per-job timeouts. Actions are pinned to
major versions (`actions/checkout@v4`, `actions/cache@v4`, `actions/upload-artifact@v4`);
the Rust toolchain uses the conventional `dtolnay/rust-toolchain@stable` channel ref with
`rustfmt` and `clippy` added in the lint job. The crate declares `rust-version = "1.95"`;
CI follows `stable`, not an MSRV pin.

## ci.yml jobs

| Job | Commands | Notes |
| --- | --- | --- |
| `lint` | `cargo fmt --all -- --check`, `cargo check --locked --all-targets`, `cargo clippy --locked --all-targets -- -D warnings` | One runner; all three must pass. `--all-targets` includes the integration tests in `tests/`. |
| `test` | `cargo test --locked` and `cargo test --locked --release` | 2-job matrix (`debug`, `release`), `fail-fast: false` so both report. |
| `release` | `cargo build --locked --release`, then upload `target/release/nova-player.exe` | Runs only after `lint` and `test` are green. Artifact `nova-player-windows-x64`, retained 14 days. |

Cargo's registry, git checkouts and `target/` are cached with `actions/cache@v4`, keyed on
`hashFiles('**/Cargo.lock')` with a per-job prefix (lint/test profile/release/package) so
debug, release and clippy artifacts do not fight over one cache entry.

## package.yml

Manual dispatch only, because packaging is a release action, not a per-commit gate. It
runs `pwsh -NoProfile -ExecutionPolicy Bypass -File tools\build.ps1 -SkipTests` unchanged:
the script builds release, stages `dist\NovaPlayer-<version>\`, zips it and prints SHA256
hashes. `-SkipTests` avoids repeating the CI test matrix. The ZIP and the staged EXE are
uploaded as an artifact. The script is unsigned and produces no installer.

`tools/build.ps1` checks for `ffmpeg` and `ffprobe` as *required* tools even with
`-SkipTests`, so this workflow installs the Chocolatey `ffmpeg` package if the runner does
not already provide them (no media, no source build). `mpv` is optional in that script and
is deliberately not installed; `yt-dlp` is not needed at all. If Chocolatey is unavailable,
the step fails with an explicit message rather than silently producing a broken archive.

## Local equivalents

Run from the repository root in PowerShell:

```powershell
cargo fmt --all -- --check
cargo check --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo test --locked --release
cargo build --locked --release
pwsh -NoProfile -ExecutionPolicy Bypass -File tools\build.ps1 -SkipTests
pwsh -NoProfile -ExecutionPolicy Bypass -File tools\build-installer.ps1 -SkipTests
```

The last two commands need `ffmpeg` and `ffprobe` on `PATH`; the first six do not.
`build-installer.ps1` also needs Inno Setup 6 (`winget install JRSoftware.InnoSetup`)
and downloads the verified vendor tools on the first run.

## Workflows

| Workflow | Trigger | Coverage |
| --- | --- | --- |
| `CI` | push/PR/manual | fmt, check, Clippy -D warnings, debug+release tests, release EXE artifact |
| `Package (manual)` | manual | portable ZIP via `tools/build.ps1 -SkipTests` |
| `Installer (manual)` | manual | downloads/verifies bundled FFmpeg, mpv and yt-dlp; compiles `NovaPlayer-Setup-*.exe`; uploads Setup + portable ZIP + SHA256SUMS |

The installer workflow installs Inno Setup and FFmpeg only on the disposable runner. It
does not execute the Setup, touch a registry, or perform an install/uninstall test; those
still require a disposable Windows VM.

## Secrets and permissions

No repository secrets are used. CI needs no `contents: write`, no signing material and no
publishing token; `actions/upload-artifact@v4` uses the workflow runtime token. The
artifact is an unsigned, unnotarized binary — code signing, an installer/MSIX and any
publication step are out of scope (see `tools/build.ps1` and `docs/BRAND.md`).

## Known limitations

- **No GUI/display tests.** Live UI automation (`tools/qa`, `TEST-MATRIX.md`) needs a
  focused desktop and a specific DISPLAY2; it is suspended and cannot run on a hosted
  runner. CI covers headless unit/integration tests only.
- **FFmpeg is not installed in CI.** `tests/smoke.rs` calls `nova_player::engine::ffmpeg_available()`
  and skips media-dependent cases when the binaries are absent. If a runner image happens
  to ship FFmpeg, those cases run headlessly (locally generated media and a loopback
  HTTP server) and take longer; CI never downloads or streams media.
- **mpv and yt-dlp are not installed.** The mpv backend has no automated coverage.
  `tests/ytdlp.rs` uses JSON fixtures and temporary fake executables/scripts, so it needs
  neither a real `yt-dlp` nor network access.
- **`tools/build.ps1` is not modified.** No `-SkipToolCheck` option exists, hence the
  conditional Chocolatey step in `package.yml`.
- **No MSRV job.** The declared minimum (1.95) is documented, not enforced; adding a
  pinned-toolchain job is a future decision.
- Release artifacts are per-run artifacts only; there is no release publishing or
  long-term retention beyond the 14-day artifact window.

# Release process — Nova Player

Scope: Windows x64, unsigned portable ZIP. Version source of truth is
`Cargo.toml` (`version = "0.1.0"`, `rust-version = "1.95"`); the packaging
script derives `dist\NovaPlayer-<version>\` and `.zip` from that field. This
is an early, actively developed project, not a production-ready release.

## Build and reproducible packaging

Prerequisites: Rust/Cargo 1.95+, `cargo` and `rustc` on `PATH`, and both
`ffmpeg` and `ffprobe` on `PATH` (hard requirements of the script). `mpv` is
optional. No administrator rights, no network calls, no installer, no signing.

```powershell
pwsh -NoProfile -ExecutionPolicy Bypass -File tools\build.ps1
# CI package job equivalent (tests already gated separately):
pwsh -NoProfile -ExecutionPolicy Bypass -File tools\build.ps1 -SkipTests
```

What the script does, in order: tool checks (`cargo`, `rustc`, `ffmpeg`,
`ffprobe` required; `mpv` warning only), reads the version from `Cargo.toml`,
`cargo build --release`, `cargo test` (unless `-SkipTests`), stages
`dist\NovaPlayer-<version>\`, zips it with `Compress-Archive`, and prints the
SHA256 of the ZIP and the staged EXE. It deletes only its own stage folder and
ZIP; other files in `dist\` are left alone. A missing
`target\release\nova-player.exe` is a hard failure.

- `-SkipBuild` stages the *existing* EXE and explicitly warns that this is
  **not** a reproducible release build. Never use it for a release.
- For byte-for-byte comparison, build from a clean tree with the same source,
  toolchain and `Cargo.lock`; the script downloads nothing and vendors no
  binaries. CI gates `fmt`/`check`/`clippy`/tests (`ci.yml`) and the manual
  `package.yml` workflow runs `build.ps1 -SkipTests` and uploads the ZIP.
  Neither workflow signs, publishes or retains artifacts long term.

## Fresh-EXE and hash verification

Verify the *staged* EXE, not just `target\release\nova-player.exe`, and launch
it once. `QA-REPORT.md` records a fresh `tools\build.ps1` run on 2026-11-28
with these values (also confirmed against the current `dist\` files):

| Artifact | SHA256 |
| --- | --- |
| `dist\NovaPlayer-0.1.0.zip` | `91C121085E95BE0162D79C62A32AFEA3CECB9C6AAE56D08B8E4E5528C75C481B` |
| `dist\NovaPlayer-0.1.0\nova-player.exe` | `CC2FEDAA03DA084B1E7918749F9AB72DA976A8367C31B06A704D7B904E1D87EE` |

```powershell
Get-FileHash -Algorithm SHA256 .\dist\NovaPlayer-0.1.0\nova-player.exe, .\dist\NovaPlayer-0.1.0.zip | Select-Object Path,Hash
.\dist\NovaPlayer-0.1.0\nova-player.exe
```

Those hashes are historical reference values for that exact build; any later
source, toolchain or packaging change will produce different bytes. Publish
the final ZIP **and** EXE hashes with each release and recompute them after
the last build or file replacement. A mismatch means the file is not the one
that was hashed — do not ship or run it. Do not use the publisher name or
SmartScreen verdict as an integrity check.

## Archive contents

Current staging copies: `nova-player.exe`, `README.md`, `LICENSE.txt`
(full MIT text plus a third-party notice), the
root `THIRD-PARTY.md`, all of `docs\` and all of `assets\` (`nova.ico`,
`nova.png`, `nova.rgba`, `make_icon.ps1`). No FFmpeg, mpv, yt-dlp or rqbit binaries
are bundled, and there is no installer or updater.

The checked-in `dist\NovaPlayer-0.1.0\` ZIP is a 2026-11-28 snapshot and is
already behind the source tree: `docs\CI.md` is absent and staged docs/README
still contain older text. Rebuild before publishing so the archive matches
the source.

## Portable install and dependency matrix

There is no `docs\INSTALL.md` in this repository. Installation is portable:
extract the ZIP anywhere and run `nova-player.exe`. Settings live in
`%APPDATA%\nova-player\settings.json`; there is no installer, registry setup
or uninstall step.

| Component | Status | Where it is used |
| --- | --- | --- |
| FFmpeg + ffprobe | Required by `build.ps1` and the native backend | `ffmpeg-sidecar` locates them; app checks `ffmpeg -version` / `ffprobe -version`; smoke tests skip silently when absent |
| mpv | Optional, recommended | Backend Auto/mpv uses `mpv.exe` over JSON IPC; discovered via `NOVA_MPV`, EXE folder, Program Files, LocalAppData, `PATH`, or an explicit path in Settings → Backend. `winget install shinchiro.mpv` |
| yt-dlp | Optional | URL resolution in the Rust core. The GPUI URL prompt is not ported yet; command-line HTTP(S) URLs go straight to FFmpeg. Discovered via `NOVA_YTDLP`, EXE folder, `PATH`, LocalAppData/APPDATA/Program Files, or Settings → Backend. `winget install yt-dlp` |
| rqbit | Optional | Magnet streaming behind the **Torrent** button and `magnet:` command-line arguments. Discovered via `NOVA_RQBIT`, `tools\`, the EXE folder or `PATH`; the Setup can bundle the official Apache-2.0 binary. |
| Segoe UI / Segoe Fluent Icons | Windows-provided | Loaded from `C:\Windows\Fonts`; never redistributed |

The archive is **unsigned** (no Authenticode, no installer/MSIX, no
notarization). Windows SmartScreen may show "Windows protected your PC" or
"Unknown publisher"; hash verification does not change that trust decision.
Users must decide whether to run it, and enterprise policy may block it.
The archive includes the project MIT license. Review the licenses of the exact
FFmpeg/mpv/yt-dlp/rqbit builds you install and the pinned crates before
redistributing (`docs\THIRD-PARTY.md`, `Cargo.lock`).

## Rollback

Close Nova first (the EXE is file-locked). Back up
`%APPDATA%\nova-player\settings.json` before downgrading: settings are shared
between versions and there is no downgrade conversion. Restore the previous
`NovaPlayer-<version>` folder or ZIP, verify its published SHA256, and run its
EXE. FFmpeg/mpv/yt-dlp/rqbit installations are unaffected. To remove the app, delete
the extracted folder; optionally remove the settings folder (this discards
resume positions and preferences).

## Verification status (only what `QA-REPORT.md` claims)

- Headless: `cargo check --all-targets` PASS; `cargo test` twice, 105 passed
  each; `cargo clippy --all-targets -- -D warnings` PASS with 0 warnings;
  `cargo build --release` PASS; fresh `tools\build.ps1` PASS with the hashes
  above.
- Live: calibration 7/7 on both backends; Native settings suite 12/12 in an
  earlier run (only open/nonblank re-verified after the final repaint); URL
  quality prompts observed live on both backends; mpv 144p short-clip
  playback PASS with rendered frame and advancing IPC time.
- Not verified: Native URL playback after Confirm, Cancel/Retry while
  fetching/resolving, audio-only playback, URL-dialog paste/Enter/Cancel/Esc,
  mpv settings in the final state, the full automated matrix, 10x stress,
  manual drag/drop, and corrupt-settings/missing-mpv notice paths. The mpv
  backend has no automated tests; GUI/Mica are manual-check only. Do not
  promote any of these to "passing" in release notes.
- Residual from QA: nonfatal ffmpeg `pcm_f32le` muxer errors during native
  shutdown; mpv HUD is an alpha-layer approximation, not true backdrop blur;
  no git worktree/commit was produced.

## Known limitations

- Native pacing is wall-clock based, not PTS-driven A/V sync; only SRT/VTT
  sidecar text is drawn (no embedded or ASS styling).
- mpv embedding uses a separate top-level overlay HWND; movement and DPI
  syncing are verified on limited setups only.
- mpv option edits take effect on the next opened file; no mpv console/IPC UI,
  EDL, chapters, disc menus, key remapping, screen-reader labels, high-contrast
  theme, installer, code signing or auto-update. `9` is bound to both volume
  down and seek-to-90%.
- URLs: one HTTP(S) URL only, no playlist expansion, login, age/geo gates or
  DRM; native cannot merge DASH audio/video; exact formats can expire between
  prompt and playback.
- Documentation drift: `README.md`, `docs\BRAND.md`, `docs\DESIGN.md` and the
  `build.ps1` header still say the app icon is not embedded, while `main.rs`
  uses `ViewportBuilder::with_icon`; `README.md`'s URL verification paragraph
  also predates the corrected evidence in `QA-REPORT.md`. Fix these in the
  source docs before shipping a release archive (this document does not edit
  them).

## Release checklist

1. Bump `Cargo.toml` version and refresh stale docs/QA statements; keep the
   archive's docs current.
2. From a clean tree: `cargo fmt --all -- --check`,
   `cargo check --locked --all-targets`,
   `cargo clippy --locked --all-targets -- -D warnings`, `cargo test --locked`,
   `cargo build --locked --release`.
3. Run `tools\build.ps1` (no `-SkipBuild`; `-SkipTests` only if CI already ran
   the tests). Confirm the staged EXE timestamp/hash changed from the previous
   artifact.
4. Verify both SHA256 values, launch the staged EXE, and confirm the ZIP
   contains all current `docs\` and `assets\` files.
5. Publish the ZIP with both hashes and the SmartScreen caveat; record which
   QA items are PASS versus UNVERIFIED. Archive the previous artifact for
   rollback.

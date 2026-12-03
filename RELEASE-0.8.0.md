# Nova Player 0.8.0 Release Prep

Status: **prepared, not published**. Do not bump the version or publish this release until the final gate passes.

Branch: `engine/release-prep` (from `main` at `2d7c1ee`).

## Scope

- Engine: local playback defaults to the Rust engine with the GPUI front end. Current video conversion is CPU YUV->BGRA before GPUI upload; a dedicated GPU video path is in progress.
- FFmpeg is used only for remote URLs and named fallback gaps (`speed != 1`, audio disabled, or explicit `NOVA_ENGINE=auto`). Unsupported local codecs error by default.
- Optional GPU player binary artifact is deferred for 0.8.0 until `nova-gpu-player` merges; document as future work, do not package a placeholder artifact.
- Packaging/release surfaces audited: `installer/nova.iss`, `tools/fetch-vendor-tools.ps1`, `packaging/linux/*`, `.github/workflows/release.yml`, `README.md`.

## Release checklist

- [ ] Final gate passes on `main`/release candidate (no version bump in this prep PR).
- [ ] Verify default local playback uses the Rust engine on supported Windows and Linux targets.
- [ ] Verify FFmpeg fallback only for remote URLs and named gaps (`speed != 1`, audio disabled, or explicit `NOVA_ENGINE=auto`).
- [ ] Verify unsupported local codecs error by default (no silent FFmpeg fallback for unsupported local codecs).
- [ ] Run full release CI workflow in dry-run mode (`workflow_dispatch`, `dry_run=true`).
- [ ] Validate Windows artifacts: `NovaPlayer-Portable-<version>.exe`, `NovaPlayer-Setup-<version>.exe`, `SHA256SUMS.txt`.
- [ ] Validate Linux artifacts: generic tarball, Ubuntu/Debian `.deb`, Fedora `.rpm`, Arch `.pkg.tar.zst`.
- [ ] Confirm no optional GPU player binary artifact is published for 0.8.0; track `nova-gpu-player` as future work.
- [ ] Smoke-test install/launch/uninstall on Windows 11 and a Wayland/X11 Linux target.
- [ ] Confirm SmartScreen/unsigned-package notes are present in release notes.
- [ ] Confirm license/source-offer files for bundled third-party tools are included in the Windows installer.
- [ ] Bump version only at the final gate, then publish through `.github/workflows/release.yml` with `dry_run=false`.

## Performance targets

| Target | Goal | Gate |
| --- | --- | --- |
| GPU front-end presentation | Local playback presents frames through the GPUI/GPU front end; current conversion path is CPU YUV->BGRA before upload. Dedicated GPU video conversion is in progress, not a 0.8.0 claim. | Required: no regression in presentation stability vs 0.7.x |
| Frame pacing | Playback follows content cadence/display refresh without presentation regressions. | Required; validate with representative 24/30/60 fps samples |
| CPU usage | Steady-state local playback CPU usage does not regress versus 0.7.x on target hardware; document CPU YUV->BGRA conversion cost. | Required; compare against 0.7.x baseline on same hardware |
| Startup/open | No user-visible regression opening local files versus 0.7.x on target hardware. | Required smoke check |
| Fallback behavior | FFmpeg is used only for remote URLs and named gaps (`speed != 1`, audio disabled, or `NOVA_ENGINE=auto`); unsupported local codecs error by default. | Required behavior check |

## Known gaps / release blockers to track

- **Playback speed control:** `speed != 1` is a named FFmpeg fallback gap; do not advertise parity until final gate confirms.
- **Audio disabled / track selection:** audio-disabled playback is a named FFmpeg fallback gap; track switching/parity gaps remain. Verify before publish.
- **Subtitle rendering/selection parity:** incomplete; keep release notes explicit.
- **Remote URLs and unsupported local codecs:** remote URLs use FFmpeg fallback. Unsupported local codecs error by default (no silent FFmpeg fallback). FFmpeg/ffprobe remain required for fallback paths.
- **Dedicated GPU video path:** CPU YUV->BGRA conversion before GPUI upload is the current path; dedicated GPU video conversion is in progress.
- **GPU player binary artifact:** deferred for 0.8.0 until `nova-gpu-player` merges. Do not add optional GPU artifact packaging/release upload until that crate/binary exists and release wiring is made correct (build, clean stale files, checksum, distinct names, fail when expected and missing).
- **Unsigned binaries/packages:** Windows SmartScreen and Linux package trust/signing expectations remain unchanged.

## Install

### Windows

1. Download `NovaPlayer-Setup-0.8.0.exe` (installer) or `NovaPlayer-Portable-0.8.0.exe` (portable) from the GitHub release.
2. Verify checksums against `SHA256SUMS.txt`.
3. Installer: run Setup, keep bundled playback tools enabled unless you manage FFmpeg/yt-dlp/rqbit separately.
4. Portable: place the EXE in a writable directory and ensure FFmpeg/ffprobe are on `PATH` for remote URLs and named fallback gaps (`speed != 1`, audio disabled, or `NOVA_ENGINE=auto`). Unsupported local codecs error by default.

### Linux

1. Download the package matching your distro, or `NovaPlayer-Linux-x86_64-0.8.0.tar.gz`.
2. Verify checksums against `SHA256SUMS.txt`.
3. Install with the distro package manager (`apt`, `dnf`, `pacman`) or extract the tarball and install `nova-player`, desktop file, and icon.
4. Ensure FFmpeg/ffprobe are on `PATH` for remote URLs and named fallback gaps (`speed != 1`, audio disabled, or `NOVA_ENGINE=auto`). Unsupported local codecs error by default. Install optional `yt-dlp`/`rqbit`/portal packages as needed.

## Rollback

### Windows

- Installer: uninstall Nova Player 0.8.0 from Apps settings, then reinstall the previous known-good release (for example 0.7.x).
- Portable: replace the 0.8.0 portable EXE with the previous portable EXE; user config/data remains in the existing Nova Player profile unless explicitly removed.
- If a GPU regression is suspected, keep FFmpeg available and validate the same file through the remote/unsupported fallback path only for diagnosis; roll back to the last stable release for normal use.

### Linux

- Distro package: install the previous package version with the package manager's downgrade/reinstall path.
- Tarball: replace the installed `nova-player` binary with the previous release binary.
- Nix: pin or roll back the flake input to the previous commit/tag and rebuild.

## Validation evidence (prep)

- Script/parser checks are recorded in the PR description / handoff report for this prep change.
- No version bump, tag, or publish was performed.

# Nova Player 0.8.0 Release Prep

Status: **prepared, not published**. Do not bump the version or publish this release until the final gate passes.

Branch: `engine/release-prep` (from `main` at `2d7c1ee`).

## Scope

- Engine: Rust/GPU playback path for local files; FFmpeg remains for remote and unsupported media paths.
- mpv is not part of the release surface.
- Packaging/release surfaces audited: `installer/nova.iss`, `tools/fetch-vendor-tools.ps1`, `packaging/linux/*`, `.github/workflows/release.yml`, `README.md`.

## Release checklist

- [ ] Final gate passes on `main`/release candidate (no version bump in this prep PR).
- [ ] Verify Rust/GPU local-file playback on supported Windows and Linux targets.
- [ ] Verify FFmpeg fallback for remote URLs and unsupported local formats/codecs.
- [ ] Confirm no mpv runtime dependency in shipped artifacts or user-facing install notes.
- [ ] Run full release CI workflow in dry-run mode (`workflow_dispatch`, `dry_run=true`).
- [ ] Validate Windows artifacts: `NovaPlayer-Portable-<version>.exe`, `NovaPlayer-Setup-<version>.exe`, `SHA256SUMS.txt`.
- [ ] Validate Linux artifacts: generic tarball, Ubuntu/Debian `.deb`, Fedora `.rpm`, Arch `.pkg.tar.zst`.
- [ ] If a GPU player binary crate exists, confirm `NovaPlayer-Gpu-<version>.exe` (or equivalent) is built, checksummed, and uploaded as a release artifact.
- [ ] Smoke-test install/launch/uninstall on Windows 11 and a Wayland/X11 Linux target.
- [ ] Confirm SmartScreen/unsigned-package notes are present in release notes.
- [ ] Confirm license/source-offer files for bundled third-party tools are included in the Windows installer.
- [ ] Bump version only at the final gate, then publish through `.github/workflows/release.yml` with `dry_run=false`.

## Performance targets

| Target | Goal | Gate |
| --- | --- | --- |
| GPU presentation | Video frames are presented through the GPU path; no CPU frame rendering in the steady-state local playback path. | Required before 0.8.0 publish |
| Frame pacing | Playback follows content cadence/display refresh without CPU-copy presentation regressions. | Required; validate with representative 24/30/60 fps samples |
| CPU usage | No CPU-side frame rendering/blit loop for supported local GPU playback; CPU usage should remain stable during steady playback. | Required; compare against 0.7.x baseline on same hardware |
| Startup/open | No user-visible regression opening local files versus 0.7.x on target hardware. | Required smoke check |
| Fallback cost | FFmpeg fallback path is acceptable for remote/unsupported media, but is not the default local-file path. | Required behavior check |

## Known gaps / release blockers to track

- **Playback speed control:** not yet at parity; do not advertise as complete until final gate confirms.
- **Audio/subtitle track selection:** track switching/parity gaps remain; verify before publish.
- **Subtitle rendering/selection parity:** incomplete; keep release notes explicit.
- **Remote/unsupported media:** still depends on FFmpeg/ffprobe; this is intentional until parity.
- **GPU player binary artifact:** release packaging includes optional GPU binary handling if a GPU player binary crate exists. No such crate/binary is present in this tree at prep time; confirm before final gate whether a separate GPU player artifact is required.
- **Unsigned binaries/packages:** Windows SmartScreen and Linux package trust/signing expectations remain unchanged.

## Install

### Windows

1. Download `NovaPlayer-Setup-0.8.0.exe` (installer) or `NovaPlayer-Portable-0.8.0.exe` (portable) from the GitHub release.
2. Verify checksums against `SHA256SUMS.txt`.
3. Installer: run Setup, keep bundled playback tools enabled unless you manage FFmpeg/yt-dlp/rqbit separately.
4. Portable: place the EXE in a writable directory and ensure FFmpeg/ffprobe are on `PATH` for remote/unsupported media.

### Linux

1. Download the package matching your distro, or `NovaPlayer-Linux-x86_64-0.8.0.tar.gz`.
2. Verify checksums against `SHA256SUMS.txt`.
3. Install with the distro package manager (`apt`, `dnf`, `pacman`) or extract the tarball and install `nova-player`, desktop file, and icon.
4. Ensure FFmpeg/ffprobe are on `PATH` for remote/unsupported media paths. Install optional `yt-dlp`/`rqbit`/portal packages as needed.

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

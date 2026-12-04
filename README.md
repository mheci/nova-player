# Nova Player

[![pre-commit.ci status](https://results.pre-commit.ci/badge/github/mheci/nova-player/main.svg)](https://results.pre-commit.ci/latest/github/mheci/nova-player/main)

A native video/audio player for Windows 11 and Wayland/X11 desktops, written in
Rust. Windows uses a Win32/Mica GPUI host; Linux uses GPUI's Wayland backend with
fractional scaling, viewporter, xdg-decoration, xdg-activation and MPRIS. Local
playback defaults to the Rust engine with the GPUI front end (CPU YUV->BGRA
conversion before upload today; dedicated GPU video path in progress). FFmpeg is
used only for remote URLs and named fallback gaps (`speed != 1`, audio disabled,
or explicit `NOVA_ENGINE=auto`); unsupported local codecs error by default.

Highlights:

- Display-aware playback: the native engine reads the monitor's current
  refresh, queues frames for the nearest refresh, and presents at the content
  cadence so VRR panels follow the source instead of the compositor.
- Optional native smooth motion: frame blending to 60 fps, 120 fps or the
  panel rate for SVP-style motion smoothing, with scene cuts preserved.
- In-player magnet links with a file picker: choose which files stream, queue
  and play, then use the normal transport controls.
- Picture-in-picture: a separate live-video window (always-on-top on Windows;
  pin it with one compositor rule on Wayland).
- Resume prompts for a saved file position and for the last playback session.
- Local and network playback, subtitles, queue/playlist, library and settings.

## Download

Stable builds ship as:

- `NovaPlayer-Portable-<version>.exe` (Windows portable)
- `NovaPlayer-Setup-<version>.exe` (Windows installer)
- `NovaPlayer-Linux-x86_64-<version>.tar.gz` (generic Linux tarball)
- `NovaPlayer-Ubuntu-<version>-amd64.deb`
- `NovaPlayer-Debian-<version>-amd64.deb`
- `NovaPlayer-Fedora-<version>-x86_64.rpm`
- `NovaPlayer-Arch-<version>-x86_64.pkg.tar.zst`

<https://github.com/mheci/nova-player/releases>

The binaries are unsigned, so Windows SmartScreen may warn about an unknown
publisher. Local playback, thumbnails, metadata and startup health work without
FFmpeg. FFmpeg/ffprobe are optional additions for remote URLs, unsupported
features and forced-FFmpeg sessions; the Setup can bundle them with yt-dlp and
rqbit under `tools\`. See `packaging/linux/README-linux.txt`.

## Build from source

### Windows

Requirements:

- Windows 10/11 x64
- Rust 1.95+ and Cargo
- FFmpeg and ffprobe on `PATH` for remote URLs and named fallback gaps
  (`speed != 1`, audio disabled, `NOVA_ENGINE=auto`, and local containers such
  as AVI/WMV/TS that Symphonia cannot demux), and for smoke tests; local files
  use the built-in Rust engine by default and unsupported local codecs error by
  default when FFmpeg is absent
- optional: yt-dlp, rqbit

```powershell
cargo build --locked --release
```

The binary is `target\release\nova-player.exe`.

Portable EXE:

```powershell
pwsh -NoProfile -File tools\build.ps1
```

The result is `dist\NovaPlayer-Portable-<version>.exe`.

Windows installer (fetches and verifies the bundled vendor tools):

```powershell
pwsh -NoProfile -File tools\build-installer.ps1
```

### Linux (Wayland / X11)

Requirements:

- Rust 1.95+ and Cargo
- Debian/Ubuntu build packages: `build-essential pkg-config cmake clang
  libclang-dev libasound2-dev libfontconfig1-dev libfreetype-dev
  libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libx11-xcb-dev
  libxcb1-dev libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev
  libxcb-xkb-dev libssl-dev`
- FFmpeg and ffprobe on `PATH` for remote URLs and named fallback gaps
  (`speed != 1`, audio disabled, `NOVA_ENGINE=auto`, AVI/WMV/TS and other
  containers Symphonia cannot demux), and for smoke tests; unsupported local
  codecs error by default when FFmpeg is absent; optional rqbit, yt-dlp

```bash
cargo build --locked --release --bin nova-player
```

The binary is `target/release/nova-player`. Release CI packages it with the
desktop file, icon and Linux README as a generic tarball and as native Ubuntu,
Debian, Fedora and Arch packages. To build a package locally after a release
build:

```bash
bash packaging/linux/deb.sh "$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)" Ubuntu dist
bash packaging/linux/deb.sh "$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)" Debian dist
bash packaging/linux/rpm.sh "$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)" dist
bash packaging/linux/arch.sh "$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)" dist
```

### NixOS

```bash
nix build .#default
nix run .#default -- /path/to/video.mkv
```

The flake exposes `packages.default`, `devShells.default` and
`nixosModules.default`. In a NixOS configuration:

```nix
{
  inputs.nova-player.url = "github:mheci/nova-player";
  outputs = { self, nixpkgs, nova-player, ... }: {
    nixosConfigurations.host = nixpkgs.lib.nixosSystem {
      modules = [
        nova-player.nixosModules.default
        { programs.nova-player.enable = true; }
      ];
    };
  };
}
```

The Nix package wraps `ffmpeg`, `yt-dlp` and `xdg-utils` on `PATH`.
Set `NOVA_RQBIT` for magnet streaming if rqbit is installed separately.

## Test

Windows:

```powershell
$env:NOVA_MUTE = '1'
cargo test --locked
```

Linux:

```bash
NOVA_MUTE=1 cargo test --locked --lib
```

Headless runs must set `NOVA_MUTE=1`. Tests that need FFmpeg, yt-dlp or rqbit
skip when those tools are unavailable. `local_without_ffmpeg.rs` runs the local
open/probe/metadata/thumbnail path with `PATH` stripped; the health check treats
FFmpeg as optional for local files.

All file and folder selectors use the system picker: the native Windows common
item dialog on Windows and the XDG desktop portal on Wayland/X11. The views only
emit intent; the host performs the pick.

## Release

Releases are built and published by `.github/workflows/release.yml`. Run
**Actions -> Release -> Run workflow**, choose a version bump or set an explicit
version, and disable the dry run. The workflow verifies the tree, builds the
Windows portable EXE and Setup, the generic Linux tarball, Ubuntu/Debian `.deb`,
Fedora `.rpm` and Arch `.pkg.tar.zst` packages, and the Nix flake, bumps
`Cargo.toml`/`Cargo.lock`, tags the release and publishes every asset.
`.github/workflows/ci.yml` runs format, check, clippy and tests on pushes and
pull requests, including a Linux Wayland build job.
`.github/workflows/packages.yml` builds the distro packages in native containers
and evaluates/builds the Nix flake.

## Dependency updates

Renovate is configured in `renovate.json` and runs at any time:

- every update type (major, minor, patch, pins, digests, replacements) is
  automerged only after every status check passes;
- lockfile maintenance, OSV/security alerts and action digest pinning are
  enabled;
- updates run in the `Africa/Cairo` timezone with up to 10 PRs per hour and 20
  concurrent PRs;
- the dependency dashboard is intentionally disabled, so each update appears
  as a normal PR.

Install the hosted [Renovate app](https://github.com/apps/renovate) for the
repository (recommended, hourly), or add a fine-grained `RENOVATE_TOKEN` secret
with Contents, Pull requests and Issues write access so
`.github/workflows/renovate.yml` can run the self-hosted action every 30
minutes.

## Automated review and hooks

Two marketplace apps review pull requests automatically:

- **Sourcery** ([marketplace](https://github.com/marketplace/sourcery-ai)) posts
  AI review comments and security findings for Rust and the other supported
  languages. `.sourcery.yaml` limits it to source and docs, skips generated,
  vendored and packaging artifacts, and ignores dependency-bot PRs.
  `AGENTS.md` carries the repository conventions Sourcery follows.
- **pre-commit.ci** ([marketplace](https://github.com/marketplace/pre-commit-ci))
  runs `.pre-commit-config.yaml`, auto-fixes formatting on PRs and autoupdates
  hook revisions weekly. Install both apps on the repository for full coverage.

Install the local hooks once:

```bash
python -m pip install pre-commit
pre-commit install
pre-commit run --all-files
```

The hosted service runs the whitespace/YAML/JSON/TOML/secret checks. The
`cargo-fmt` and `cargo-clippy` hooks are available locally and are skipped by
pre-commit.ci because the hosted image does not guarantee a Rust toolchain;
Windows and Linux CI run the full Rust checks.

## Layout

- `src\` - playback engines, library, UI and platform integration
- `tests\` - headless playback, yt-dlp and smoke tests
- `installer\` - Inno Setup script
- `packaging\linux\` - desktop file, icon, Linux notes and package scripts
- `flake.nix` - Nix package, dev shell and NixOS module
- `tools\` - build, installer and verified vendor-fetch scripts
- `assets\` - app icon and its generator
- `third_party\` - vendored build dependencies

## License

MIT; see [LICENSE](LICENSE). Third-party components and tools keep their own
licenses; see [NOTICE](NOTICE) and [THIRD-PARTY.md](THIRD-PARTY.md).

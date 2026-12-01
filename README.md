# Nova Player

A native video/audio player for Windows 11 and Wayland/X11 desktops, written in
Rust. Windows uses a Win32/Mica GPUI host; Linux uses GPUI's Wayland backend with
fractional scaling, viewporter, xdg-decoration, xdg-activation and MPRIS. Both
front ends share the native FFmpeg engine and the optional **mpv** backend.

Highlights:

- In-player magnet links with a file picker: choose which files stream, queue
  and play, then use the normal transport controls.
- Picture-in-picture: a separate live-video window (always-on-top on Windows;
  pin it with one compositor rule on Wayland).
- Resume prompts for a saved file position and for the last playback session.
- Local and network playback, subtitles, queue/playlist, library and settings.

## Download

Stable builds ship as one portable EXE, one Windows Setup executable and one
Linux tarball:

<https://github.com/mheci/nova-player/releases>

The binaries are unsigned, so Windows SmartScreen may warn about an unknown
publisher. The portable EXE needs FFmpeg and ffprobe on `PATH`; the Setup can
bundle FFmpeg, mpv, yt-dlp and rqbit under `tools\`. The Linux tarball needs
FFmpeg/ffprobe on `PATH`; see `packaging/linux/README-linux.txt`.

## Build from source

### Windows

Requirements:

- Windows 10/11 x64
- Rust 1.95+ and Cargo
- FFmpeg and ffprobe on `PATH` for the native backend and smoke tests
- optional: mpv, yt-dlp, rqbit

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
- FFmpeg and ffprobe on `PATH`; optional rqbit, yt-dlp, mpv

```bash
cargo build --locked --release --bin nova-player
```

The binary is `target/release/nova-player`. The release workflow packages it
with the desktop file, icon and Linux README as
`NovaPlayer-Linux-x86_64-<version>.tar.gz`.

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

Headless runs must set `NOVA_MUTE=1`. Tests that need FFmpeg, mpv, yt-dlp or
rqbit skip when those tools are unavailable.

## Release

Releases are built and published by `.github/workflows/release.yml`. Run
**Actions -> Release -> Run workflow**, choose a version bump or set an explicit
version, and disable the dry run. The workflow verifies the tree, builds
`NovaPlayer-Portable-<version>.exe`, `NovaPlayer-Setup-<version>.exe` and
`NovaPlayer-Linux-x86_64-<version>.tar.gz`, bumps `Cargo.toml`/`Cargo.lock`,
tags the release and publishes all three files. `.github/workflows/ci.yml` runs
format, check, clippy and tests on pushes and pull requests, including a Linux
Wayland build job.

## Layout

- `src\` - playback engines, library, UI and platform integration
- `tests\` - headless playback, mpv, yt-dlp and smoke tests
- `installer\` - Inno Setup script
- `packaging\linux\` - desktop file, icon and Linux notes
- `tools\` - build, installer and verified vendor-fetch scripts
- `assets\` - app icon and its generator
- `third_party\` - vendored build dependencies

## License

MIT; see [LICENSE](LICENSE). Third-party components and tools keep their own
licenses; see [NOTICE](NOTICE) and [THIRD-PARTY.md](THIRD-PARTY.md).

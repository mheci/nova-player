# Nova Player

A Windows-only video/audio player with a native Windows 11 GPUI interface, written in Rust.
It has an optional **mpv** backend and a built-in **native FFmpeg** backend.

## Download

Stable builds ship as one portable EXE and one Windows Setup executable:

<https://github.com/mheci/nova-player/releases>

The binaries are unsigned, so Windows SmartScreen may warn about an unknown
publisher. The portable EXE needs FFmpeg and ffprobe on `PATH`; the Setup can
bundle FFmpeg, mpv, yt-dlp and rqbit under `tools\`.

## Build from source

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

## Test

```powershell
$env:NOVA_MUTE = '1'
cargo test --locked
```

Headless runs must set `NOVA_MUTE=1`. Tests that need FFmpeg, mpv, yt-dlp or
rqbit skip when those tools are unavailable.

## Release

Releases are built and published by `.github/workflows/release.yml`. Run
**Actions -> Release -> Run workflow**, choose a version bump or set an explicit
version, and disable the dry run. The workflow verifies the tree, builds
`NovaPlayer-Portable-<version>.exe` and `NovaPlayer-Setup-<version>.exe`, bumps
`Cargo.toml`/`Cargo.lock`, tags the release and publishes both files.
`.github/workflows/ci.yml` runs format, check, clippy and tests on pushes and
pull requests.

## Layout

- `src\` - playback engines, library, UI and platform integration
- `tests\` - headless playback, mpv, yt-dlp and smoke tests
- `installer\` - Inno Setup script
- `tools\` - build, installer and verified vendor-fetch scripts
- `assets\` - app icon and its generator
- `third_party\` - vendored build dependencies

## License

MIT; see [LICENSE](LICENSE). Third-party components and tools keep their own
licenses; see [NOTICE](NOTICE) and [THIRD-PARTY.md](THIRD-PARTY.md).

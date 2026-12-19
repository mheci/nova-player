# Third-party components

Nova Player is licensed under the MIT license (see `LICENSE`). This file lists
what the portable EXE, Windows Setup and Linux tarball depend on; each component
keeps its own license. Verify the license of the exact versions in `Cargo.lock`
and of any FFmpeg build you ship before redistributing. The portable build
downloads nothing. The installer vendor fetch caches verified external binaries
under ignored `vendor/`; they are not committed to the repository.

For the Rust engine (`nova-*` crates) dependency inventory, license
classification, copyleft review, bundled test fixtures, and FFmpeg/mpv status,
see `docs/rust-engine-license-report.md` (generated 2026-12-03 from
`cargo metadata --locked --offline`).

## Build-time (Rust crates)

Transitive dependencies are pinned in `Cargo.lock`. The complete Rust engine
inventory (all `nova-*` crates and their transitive normal/build/dev
dependencies, license expressions, sources, copyleft review, bundled fixtures,
and FFmpeg/mpv status) is in `docs/rust-engine-license-report.md`.

### Key direct/runtime components

| Component | Role | License (crate metadata) |
| --- | --- | --- |
| `gpui` (0.2.2) | Native window, GPU rendering and UI layout | Apache-2.0 (verify exact crate license in Cargo.lock/metadata) |
| `image` (0.25), `smallvec` (1) | Decoded frames handed to GPUI as `RenderImage` | MIT OR Apache-2.0 (typical; verify exact versions) |
| `ffmpeg-sidecar` (2.7.1) | Locating and spawning FFmpeg/ffprobe subprocesses | MIT |
| `rodio` (0.23) | Audio output for the native backend | MIT OR Apache-2.0 (verify exact version) |
| `wsola` (0.3.0) | Pure-Rust pitch-preserving tempo for Rust playback (0.5x-2x) | MIT |
| `serde`, `serde_json` | Settings persistence, JSON IPC and torrent metadata | MIT OR Apache-2.0 |
| `rfd` (0.18) | Native open-file dialogs (portal on Linux) | MIT (verify exact version) |
| `windows` (0.62) | Native HWND discovery, geometry, DWM attributes and clipboard | MIT OR Apache-2.0 |
| `mpris-server` (0.11) | MPRIS media controls on Wayland/KDE/GNOME | MPL-2.0 |
| `async-io`, `futures-lite` | MPRIS worker scheduling on Linux | Apache-2.0 OR MIT |
| `xattr` (local shim, `third_party/xattr`) | `setxattr(2)` shim for zed-async-tar on Linux | MIT |
| `stacksafe-macro` (local patch, `third_party/stacksafe-macro`) | stacksafe proc-macro patch for gpui | Apache-2.0 (see `third_party/stacksafe-macro/LICENSE-APACHE`) |

### Rust engine compliance notes (2026-12-03 audit)

- **No AGPL/GPL/LGPL hard conflict found** in resolved nova-* dependency license expressions when OR-license options are selected permissively. Two OR-licensed packages require explicit selection: `self_cell` (`Apache-2.0 OR GPL-2.0-only`, select Apache-2.0) and `r-efi` (`MIT OR Apache-2.0 OR LGPL-2.1-or-later`, select MIT/Apache-2.0).
- **MPL-2.0 (file-level copyleft)**: Symphonia crates, `mpris-server`, `dwrote`, `option-ext`, and build dep `cbindgen` are MPL-2.0. Preserve notices; modified MPL-covered source files must remain available under MPL.
- **Font/data notices**: `epaint_default_fonts` carries OFL-1.1/Ubuntu-font-1.0 terms; `webpki-roots` is CDLA-Permissive-2.0. Include required notices in distributions that ship these components.
- **Bundled test fixtures**: nova-* crates include small generated/repo-authored audio/video/subtitle fixtures; see report for paths and provenance. `crates/nova-e2e/tests/data/README.md` documents FFmpeg-lavfi generation.
- **FFmpeg/mpv**: external tools/programs, not bundled by nova-* crates. FFmpeg installer bundling is GPL-3.0-or-later with separate source-offer obligations; mpv remains external. See NOTICE and installer license manifests.

Use `cargo metadata --locked` / `cargo tree --locked` for the complete resolved
graph.

## Bundled fonts

- **Geist** (Regular, Medium, SemiBold and Bold) by Vercel and Basement Studio,
  licensed under the SIL Open Font License 1.1. The font files are embedded in
  the binary from `assets/fonts/`; the license text is
  `assets/fonts/OFL.txt`. The OFL permits bundling and redistribution and
  requires the license to travel with the fonts.

## Runtime tools

The portable EXE does not bundle runtime tools. The Windows Setup can
install these separate programs under `tools\`:

- **FFmpeg + ffprobe** from Gyan Doshi's release-full build. Optional for local
  files, thumbnails and metadata; required for remote URLs, unsupported formats
  and the FFmpeg-only smoke tests. This static full build is GPL-3.0-or-later
  and includes additional GPL components.
- **yt-dlp**. Resolves supported URLs. yt-dlp is Unlicense; the official Windows
  executable is PyInstaller-based and includes additional licensed components.
- **rqbit**. Streams magnet links over a loopback HTTP interface. rqbit is
  Apache-2.0; its statically linked Rust dependencies keep their own licenses.
- **Segoe UI / Segoe Fluent Icons** are loaded from `C:\Windows\Fonts`; provided
  by Windows and never redistributed by Nova. On Linux the player uses the
  system font stack (`Noto Sans` by default).

The Setup writes exact versions, archive URLs, SHA256 hashes, license texts and
source links under `licenses\`. Read `licenses\tools-manifest.json` and
`licenses\SOURCE-OFFER.txt` before redistributing an installer.

## Artwork

`assets/nova.ico`, `assets/nova.png` and `assets/nova.rgba` are generated by
`assets/make_icon.ps1` from simple shapes and solid colours. No third-party
artwork, icons or fonts are embedded.

## Distribution notes

`tools/build.ps1` produces an **unsigned, un-installed** archive: an EXE plus
README, license notice, this file, docs and assets. `tools/build-installer.ps1`
produces a separate unsigned Setup and can bundle the runtime tools listed
above. Code signing and publishing are out of scope. GPL/LGPL source
availability, the complete dependency source set and written-offer requirements
need counsel review before an installer is presented as a supported release.

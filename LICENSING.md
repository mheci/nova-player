# Licensing

Nova Player is licensed under the MIT License (`LICENSE`).

## Third-party Rust crates

Third-party Rust crates keep their own licenses. The resolved dependency
inventory for the Rust engine (`nova-*` crates and transitive dependencies) is
documented in `docs/rust-engine-license-report.md`. When an OR-license gives a
permissive option, Nova selects the permissive option: `self_cell` is used under
`Apache-2.0` (not `GPL-2.0-only`), and `r-efi` is used under `MIT OR Apache-2.0`
(not `LGPL-2.1-or-later`).

## FFmpeg

FFmpeg/ffprobe are separate programs, not linked into Nova. Nova can spawn them
as separate processes through `ffmpeg-sidecar` (MIT). When the Windows installer
bundles FFmpeg/ffprobe builds, those binaries are separate GPL-3.0-or-later
works; their GPL source-offer and compliance obligations apply to FFmpeg, not to
Nova. Distributing a separate GPL FFmpeg executable alongside MIT-licensed Nova
is mere aggregation, not a derivative work of Nova.

## mpv

mpv is not bundled by Nova. If a user configures Nova to use an external mpv
installation, mpv remains a separate program under its own license.

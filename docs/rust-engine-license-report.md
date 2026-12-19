# Rust engine dependency license report

Generated: 2026-12-03 (local cargo metadata audit).

## Scope

This report covers the Rust engine workspace crates (`nova-*`) and their transitive dependencies as resolved by `cargo metadata --format-version 1 --locked` from `Cargo.lock`.

Workspace nova crates:

- `nova-app-engine` 0.1.0
- `nova-audio` 0.1.0
- `nova-d3d11-wgpu` 0.1.0
- `nova-e2e` 0.1.0
- `nova-engine` 0.1.0
- `nova-gpu-player` 0.1.0
- `nova-hdr` 0.1.0
- `nova-hwdecode` 0.1.0
- `nova-magnet` 0.1.0
- `nova-media` 0.1.0
- `nova-media-playback` 0.1.0
- `nova-playback` 0.1.0
- `nova-player` 0.7.2
- `nova-render` 0.1.0
- `nova-source` 0.1.0
- `nova-subtitle` 0.1.0
- `nova-url-playback` 0.1.0
- `nova-ytdlp` 0.1.0

Totals: 18 workspace nova crates, 959 external transitive dependencies (959 normal/build, 0 dev-only).

## Methodology

- Inventory and dependency graph: `cargo metadata --format-version 1 --locked --offline` (Cargo.lock-resolved).
- License fields: `cargo metadata` package `license` and `license_file` metadata; registry manifests in Cargo cache inspected for flagged packages.
- crates.io verification (as of 2026-12-03): checked current version/license records via `https://crates.io/api/v1/crates/<name>` for key flagged packages: `self_cell`, `webpki-roots`, `mpris-server`. All matched lockfile versions and reported license metadata.
- Copyleft/conflict review: scanned all external dependency license expressions for GPL/AGPL/LGPL/MPL and other notable terms; manually reviewed reverse dependency chains for flagged packages.
- Reproducible regeneration: `python tools/generate-rust-engine-license-report.py` (or pass a cargo metadata JSON path). CI should fail if this report differs from regenerated output for the same `Cargo.lock`.
- This report is an engineering audit, not legal advice. GPL/LGPL/installer distribution obligations require counsel review before release.

## Project license

Nova Player is MIT-licensed (`LICENSE`). The root package declares `license = "MIT"`; nova-* workspace crates declare `MIT`.

## Top risks / conflicts

| Risk | Severity | Why | Mitigation |
| --- | --- | --- | --- |
| `self_cell` is `Apache-2.0 OR GPL-2.0-only` | High (if GPL option selected) | GPL-2.0-only is incompatible with distributing the combined work under MIT-only terms; crate is pulled by `cosmic-text` and `epaint`. | Select Apache-2.0 license option; record selection in compliance docs; do not select GPL-2.0-only. |
| `r-efi` is `MIT OR Apache-2.0 OR LGPL-2.1-or-later` | Medium (if LGPL option selected) | LGPL option imposes weak-copyleft/relinking/source-availability duties for that component; pulled by `getrandom`. | Select MIT or Apache-2.0 option; document selection. |
| MPL-2.0 family (Symphonia, mpris-server, dwrote, option-ext, cbindgen) | Medium | MPL-2.0 is file-level copyleft: modified MPL-covered files must remain available under MPL; source distribution obligations apply. | Keep MPL components unmodified where possible; if modified, publish modified MPL files and preserve notices; include MPL license text in distributions. |
| Font/data licenses in egui/webpki roots (`OFL-1.1`, `Ubuntu-font-1.0`, `CDLA-Permissive-2.0`) | Medium | Font/data licenses require attribution and license-text inclusion; Ubuntu-font-1.0 has specific attribution/redistribution terms. | Include required font/license notices in binary/source distributions; review egui default font bundle obligations before shipping nova-render/GUI artifacts. |
| Bundled/generated test media fixtures | Low | Fixtures are in-repo test assets; provenance must remain clear for redistribution/audit. | Keep fixture provenance documented; do not add third-party media without license records. |

## Copyleft / notable license findings

| Package | Version | License | Scope | Reverse deps (sample) | Assessment |
| --- | --- | --- | --- | --- | --- |
| `cbindgen` | 0.28.0 | `MPL-2.0` | normal/build | `gpui` (build) | MPL-2.0 build dependency (gpui build script); not linked into runtime binary. |
| `dwrote` | 0.11.5 | `MPL-2.0` | normal/build | `zed-font-kit` (normal) | MPL-2.0 file-level copyleft; preserve notices; modified files must remain MPL. |
| `epaint_default_fonts` | 0.38.0 | `(MIT OR Apache-2.0) AND OFL-1.1 AND Ubuntu-font-1.0` | normal/build | `epaint` (normal) | Font license obligations: include license texts/attribution with distributed fonts. |
| `libfuzzer-sys` | 0.4.13 | `(MIT OR Apache-2.0) AND NCSA` | normal/build | `rav1e` (normal) | Permissive NCSA term included; preserve notice; verify rav1e/libfuzzer-sys cfg(fuzzing) only path. |
| `mpris-server` | 0.11.0 | `MPL-2.0` | normal/build | `nova-player` (normal) | MPL-2.0 file-level copyleft; preserve notices; modified files must remain MPL. |
| `option-ext` | 0.2.0 | `MPL-2.0` | normal/build | `dirs-sys` (normal) | MPL-2.0 file-level copyleft; preserve notices; modified files must remain MPL. |
| `r-efi` | 5.3.0 | `MIT OR Apache-2.0 OR LGPL-2.1-or-later` | normal/build | `getrandom` (normal) | OR-license: LGPL option has weak-copyleft duties; select MIT/Apache-2.0. |
| `r-efi` | 6.0.0 | `MIT OR Apache-2.0 OR LGPL-2.1-or-later` | normal/build | `getrandom` (normal) | OR-license: LGPL option has weak-copyleft duties; select MIT/Apache-2.0. |
| `self_cell` | 1.3.0 | `Apache-2.0 OR GPL-2.0-only` | normal/build | `cosmic-text` (normal), `cosmic-text` (normal), `epaint` (normal) | OR-license: GPL option incompatible if selected; select Apache-2.0. |
| `symphonia` | 0.5.5 | `MPL-2.0` | normal/build | `rodio` (normal) | MPL-2.0 file-level copyleft; preserve notices; modified files must remain MPL. |
| `symphonia` | 0.6.1 | `MPL-2.0` | normal/build | `nova-media` (normal) | MPL-2.0 file-level copyleft; preserve notices; modified files must remain MPL. |
| `symphonia-bundle-flac` | 0.5.5 | `MPL-2.0` | normal/build | `symphonia` (normal) | MPL-2.0 file-level copyleft; preserve notices; modified files must remain MPL. |
| `symphonia-bundle-flac` | 0.6.1 | `MPL-2.0` | normal/build | `symphonia` (normal) | MPL-2.0 file-level copyleft; preserve notices; modified files must remain MPL. |
| `symphonia-bundle-mp3` | 0.5.5 | `MPL-2.0` | normal/build | `symphonia` (normal) | MPL-2.0 file-level copyleft; preserve notices; modified files must remain MPL. |
| `symphonia-bundle-mp3` | 0.6.1 | `MPL-2.0` | normal/build | `symphonia` (normal) | MPL-2.0 file-level copyleft; preserve notices; modified files must remain MPL. |
| `symphonia-codec-aac` | 0.5.5 | `MPL-2.0` | normal/build | `symphonia` (normal) | MPL-2.0 file-level copyleft; preserve notices; modified files must remain MPL. |
| `symphonia-codec-aac` | 0.6.1 | `MPL-2.0` | normal/build | `symphonia` (normal) | MPL-2.0 file-level copyleft; preserve notices; modified files must remain MPL. |
| `symphonia-codec-adpcm` | 0.6.1 | `MPL-2.0` | normal/build | `symphonia` (normal) | MPL-2.0 file-level copyleft; preserve notices; modified files must remain MPL. |
| `symphonia-codec-alac` | 0.6.1 | `MPL-2.0` | normal/build | `symphonia` (normal) | MPL-2.0 file-level copyleft; preserve notices; modified files must remain MPL. |
| `symphonia-codec-pcm` | 0.5.5 | `MPL-2.0` | normal/build | `symphonia` (normal) | MPL-2.0 file-level copyleft; preserve notices; modified files must remain MPL. |
| `symphonia-codec-pcm` | 0.6.1 | `MPL-2.0` | normal/build | `symphonia` (normal) | MPL-2.0 file-level copyleft; preserve notices; modified files must remain MPL. |
| `symphonia-codec-vorbis` | 0.5.5 | `MPL-2.0` | normal/build | `symphonia` (normal) | MPL-2.0 file-level copyleft; preserve notices; modified files must remain MPL. |
| `symphonia-codec-vorbis` | 0.6.1 | `MPL-2.0` | normal/build | `symphonia` (normal) | MPL-2.0 file-level copyleft; preserve notices; modified files must remain MPL. |
| `symphonia-common` | 0.6.1 | `MPL-2.0` | normal/build | `symphonia-bundle-flac` (normal), `symphonia-codec-aac` (normal), `symphonia-codec-alac` (normal), `symphonia-codec-vorbis` (normal), +4 more | MPL-2.0 file-level copyleft; preserve notices; modified files must remain MPL. |
| `symphonia-core` | 0.5.5 | `MPL-2.0` | normal/build | `symphonia` (normal), `symphonia-bundle-flac` (normal), `symphonia-bundle-mp3` (normal), `symphonia-codec-aac` (normal), +7 more | MPL-2.0 file-level copyleft; preserve notices; modified files must remain MPL. |
| `symphonia-core` | 0.6.1 | `MPL-2.0` | normal/build | `nova-magnet` (normal), `nova-source` (normal), `symphonia` (normal), `symphonia-bundle-flac` (normal), +13 more | MPL-2.0 file-level copyleft; preserve notices; modified files must remain MPL. |
| `symphonia-format-caf` | 0.6.1 | `MPL-2.0` | normal/build | `symphonia` (normal) | MPL-2.0 file-level copyleft; preserve notices; modified files must remain MPL. |
| `symphonia-format-isomp4` | 0.5.5 | `MPL-2.0` | normal/build | `symphonia` (normal) | MPL-2.0 file-level copyleft; preserve notices; modified files must remain MPL. |
| `symphonia-format-isomp4` | 0.6.1 | `MPL-2.0` | normal/build | `symphonia` (normal) | MPL-2.0 file-level copyleft; preserve notices; modified files must remain MPL. |
| `symphonia-format-mkv` | 0.6.1 | `MPL-2.0` | normal/build | `symphonia` (normal) | MPL-2.0 file-level copyleft; preserve notices; modified files must remain MPL. |
| `symphonia-format-ogg` | 0.5.5 | `MPL-2.0` | normal/build | `symphonia` (normal) | MPL-2.0 file-level copyleft; preserve notices; modified files must remain MPL. |
| `symphonia-format-ogg` | 0.6.1 | `MPL-2.0` | normal/build | `symphonia` (normal) | MPL-2.0 file-level copyleft; preserve notices; modified files must remain MPL. |
| `symphonia-format-riff` | 0.5.5 | `MPL-2.0` | normal/build | `symphonia` (normal) | MPL-2.0 file-level copyleft; preserve notices; modified files must remain MPL. |
| `symphonia-format-riff` | 0.6.1 | `MPL-2.0` | normal/build | `symphonia` (normal) | MPL-2.0 file-level copyleft; preserve notices; modified files must remain MPL. |
| `symphonia-metadata` | 0.5.5 | `MPL-2.0` | normal/build | `symphonia` (normal), `symphonia-bundle-flac` (normal), `symphonia-bundle-mp3` (normal), `symphonia-format-isomp4` (normal), +3 more | MPL-2.0 file-level copyleft; preserve notices; modified files must remain MPL. |
| `symphonia-metadata` | 0.6.1 | `MPL-2.0` | normal/build | `symphonia` (normal), `symphonia-bundle-flac` (normal), `symphonia-common` (normal), `symphonia-format-isomp4` (normal), +2 more | MPL-2.0 file-level copyleft; preserve notices; modified files must remain MPL. |
| `symphonia-utils-xiph` | 0.5.5 | `MPL-2.0` | normal/build | `symphonia-bundle-flac` (normal), `symphonia-codec-vorbis` (normal), `symphonia-format-isomp4` (normal), `symphonia-format-ogg` (normal) | MPL-2.0 file-level copyleft; preserve notices; modified files must remain MPL. |
| `webpki-roots` | 1.0.12 | `CDLA-Permissive-2.0` | normal/build | `ureq` (normal) | Permissive data license; include required notice/attribution as applicable. |

## Bundled fixtures / assets in nova-* crates

| Path | Size (bytes) | Kind | Provenance / license note |
| --- | ---: | --- | --- |
| `crates/nova-e2e/tests/data/h264_32s.mp4` | 738650 | test media | Generated from FFmpeg lavfi sources; documented in crates/nova-e2e/tests/data/README.md; repo MIT. |
| `crates/nova-e2e/tests/data/hevc_32s.mp4` | 437741 | test media | Generated from FFmpeg lavfi sources; documented in crates/nova-e2e/tests/data/README.md; repo MIT. |
| `crates/nova-e2e/tests/data/h264_1080p_3s.mp4` | 27563 | test media | Generated from FFmpeg lavfi sources; documented in crates/nova-e2e/tests/data/README.md; repo MIT. |
| `crates/nova-e2e/tests/data/hevc_1080p_3s.mp4` | 28386 | test media | Generated from FFmpeg lavfi sources; documented in crates/nova-e2e/tests/data/README.md; repo MIT. |
| `crates/nova-url-playback/tests/data/h264_1080p_32s.mp4` | 264814 | test media | Generated synthetic lavfi test fixture for pure-Rust HTTP range playback tests; repo MIT. |
| `crates/nova-media-playback/tests/data/ac3_first_aac_second.mkv` | 133957 | test media | Generated synthetic multi-track audio selection fixture; repo MIT. |
| `crates/nova-app-engine/tests/data/h264_aac_720p_10s.mp4` | 121429 | test media | Repo test fixture; added in nova-app-engine work (commit b37aaea/8bf96dc lineage). Confirm generation/provenance before external redistribution. |
| `crates/nova-app-engine/tests/data/h264_aac_1080p_3s.mp4` | 56233 | test media | Repo test fixture; confirm generation/provenance before external redistribution. |
| `crates/nova-app-engine/tests/data/h264_aac_720p_3s_chapters.mp4` | 41211 | test media | Repo test fixture; confirm generation/provenance before external redistribution. |
| `crates/nova-app-engine/tests/data/h264_aac_720p_3s.mp4` | 40557 | test media | Repo test fixture; confirm generation/provenance before external redistribution. |
| `crates/nova-media-playback/tests/data/nova_71.mp4` | 36834 | test media | Repo test fixture; confirm generation/provenance before external redistribution. |
| `crates/nova-media-playback/tests/data/nova_71.m4a` | 34568 | test audio | Repo test fixture; confirm generation/provenance before external redistribution. |
| `crates/nova-media-playback/tests/data/nova_51.m4a` | 34114 | test audio | Repo test fixture; confirm generation/provenance before external redistribution. |
| `crates/nova-media-playback/tests/data/nova_stereo.m4a` | 14428 | test audio | Repo test fixture; confirm generation/provenance before external redistribution. |
| `crates/nova-media-playback/tests/data/nova_mono.m4a` | 12874 | test audio | Repo test fixture; confirm generation/provenance before external redistribution. |
| `crates/nova-media-playback/tests/data/nova_stall.m4a` | 4133 | test audio | Repo test fixture; confirm generation/provenance before external redistribution. |
| `crates/nova-media/tests/data/multi_audio_720p.mp4` | 76295 | test media | Generated synthetic multi-audio demux test fixture; repo MIT. |
| `crates/nova-media/tests/data/multi_1080p_hevc.mkv` | 61410 | test media | Generated synthetic HEVC Matroska demux test fixture; repo MIT. |
| `crates/nova-media/tests/data/ass_cues.mkv` | 38494 | test media | Generated synthetic embedded ASS subtitle Matroska fixture; repo MIT. |
| `crates/nova-media/tests/data/small_b.mp4` | 7482 | test media | Repo test fixture; confirm generation/provenance before external redistribution. |
| `crates/nova-media/tests/data/tagged.mkv` | 4127 | test media | Generated synthetic metadata tag normalization fixture; repo MIT. |
| `crates/nova-media/tests/data/tagged.m4a` | 3334 | test audio | Generated synthetic metadata tag normalization fixture; repo MIT. |
| `crates/nova-media/tests/data/tagged.mp3` | 3028 | test audio | Generated synthetic metadata tag normalization fixture; repo MIT. |
| `crates/nova-subtitle/fixtures/advanced.ass` | 1059 | subtitle fixture | Repo-authored test fixture; MIT repo license. |
| `crates/nova-subtitle/fixtures/basic.srt` | 252 | subtitle fixture | Repo-authored test fixture; MIT repo license. |

No third-party font binaries were found in `crates/`. The root app bundles Geist fonts under `assets/fonts/OFL.txt` (already documented in THIRD-PARTY.md).

## FFmpeg / mpv status

- **FFmpeg/ffprobe**: External runtime tools, not Rust crate dependencies of nova-* crates. `ffmpeg-sidecar` (2.7.1, MIT) is a Rust helper crate used by the app for locating/spawning FFmpeg/ffprobe subprocesses; it does not bundle FFmpeg binaries. The Windows installer can bundle Gyan FFmpeg release-full builds (GPL-3.0-or-later) under `tools/`; see NOTICE/THIRD-PARTY and installer `licenses/` manifest. GPL distribution/source-offer obligations require legal review before publication.
- **mpv**: External optional player/runtime integration. No mpv source/binary is bundled by nova-* crates. `src/mpv_options.rs` contains factual option names/forms/tokens derived from public mpv docs; manual prose is not copied. mpv remains a separate program with its own license obligations when distributed.
- **rusty_ffmpeg / libav bindings**: Not present in resolved nova-* dependency graph.

## Full external dependency inventory

Columns: Scope is `normal/build` or `dev-only` relative to nova-* crates.

| Package | Version | License | Source | Repository | Scope |
| --- | --- | --- | --- | --- | --- |
| `ab_glyph` | 0.2.32 | `Apache-2.0` | crates.io | https://github.com/alexheretic/ab-glyph | normal/build |
| `ab_glyph_rasterizer` | 0.1.10 | `Apache-2.0` | crates.io | https://github.com/alexheretic/ab-glyph | normal/build |
| `accesskit` | 0.25.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/AccessKit/accesskit | normal/build |
| `adler2` | 2.0.1 | `0BSD OR MIT OR Apache-2.0` | crates.io | https://github.com/oyvindln/adler2 | normal/build |
| `aes` | 0.8.4 | `MIT OR Apache-2.0` | crates.io | https://github.com/RustCrypto/block-ciphers | normal/build |
| `aes` | 0.9.4 | `MIT OR Apache-2.0` | crates.io | https://github.com/RustCrypto/block-ciphers | normal/build |
| `ahash` | 0.8.15 | `MIT OR Apache-2.0` | crates.io | https://github.com/tkaitchuck/ahash | normal/build |
| `aho-corasick` | 1.1.5 | `Unlicense OR MIT` | crates.io | https://github.com/BurntSushi/aho-corasick | normal/build |
| `aligned` | 0.4.3 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-embedded-community/aligned | normal/build |
| `aligned-vec` | 0.6.4 | `MIT` | crates.io | https://github.com/sarah-ek/aligned-vec/ | normal/build |
| `allocator-api2` | 0.2.22 | `MIT OR Apache-2.0` | crates.io | https://github.com/zakarumych/allocator-api2 | normal/build |
| `alsa` | 0.11.0 | `Apache-2.0/MIT` | crates.io | https://github.com/diwic/alsa-rs | normal/build |
| `alsa-sys` | 0.4.0 | `MIT` | crates.io | https://github.com/diwic/alsa-sys | normal/build |
| `android-activity` | 0.6.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-mobile/android-activity | normal/build |
| `android-properties` | 0.2.2 | `MIT` | crates.io | https://github.com/miklelappo/android-properties | normal/build |
| `android_system_properties` | 0.1.7 | `MIT OR Apache-2.0` | crates.io | https://github.com/nical/android_system_properties | normal/build |
| `anyhow` | 1.0.105 | `MIT OR Apache-2.0` | crates.io | https://github.com/dtolnay/anyhow | normal/build |
| `apple-native-keyring-store` | 1.0.3 | `MIT OR Apache-2.0` | crates.io | https://github.com/open-source-cooperative/apple-native-keyring-store.git | normal/build |
| `ar_archive_writer` | 0.5.5 | `Apache-2.0 WITH LLVM-exception` | crates.io | https://github.com/rust-lang/ar_archive_writer | normal/build |
| `arbitrary` | 1.5.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-fuzz/arbitrary/ | normal/build |
| `arboard` | 3.7.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/1Password/arboard | normal/build |
| `arg_enum_proc_macro` | 0.3.4 | `MIT` | crates.io | https://github.com/lu-zero/arg_enum_proc_macro | normal/build |
| `arrayref` | 0.3.9 | `BSD-2-Clause` | crates.io | https://github.com/droundy/arrayref | normal/build |
| `arrayvec` | 0.7.9 | `MIT OR Apache-2.0` | crates.io | https://github.com/bluss/arrayvec | normal/build |
| `as-raw-xcb-connection` | 1.0.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/psychon/as-raw-xcb-connection | normal/build |
| `as-slice` | 0.2.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/japaric/as-slice | normal/build |
| `ash` | 0.38.0+1.3.281 | `MIT OR Apache-2.0` | crates.io | https://github.com/ash-rs/ash | normal/build |
| `ash-window` | 0.13.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/ash-rs/ash | normal/build |
| `ashpd` | 0.11.1 | `MIT` | crates.io | https://github.com/bilelmoussaoui/ashpd | normal/build |
| `ashpd` | 0.12.3 | `MIT` | crates.io | https://github.com/bilelmoussaoui/ashpd | normal/build |
| `async-broadcast` | 0.7.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/smol-rs/async-broadcast | normal/build |
| `async-channel` | 1.9.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/smol-rs/async-channel | normal/build |
| `async-channel` | 2.5.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/smol-rs/async-channel | normal/build |
| `async-compression` | 0.4.54 | `MIT OR Apache-2.0` | crates.io | https://github.com/Nullus157/async-compression | normal/build |
| `async-executor` | 1.14.1 | `Apache-2.0 OR MIT` | crates.io | https://github.com/smol-rs/async-executor | normal/build |
| `async-fs` | 2.2.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/smol-rs/async-fs | normal/build |
| `async-global-executor` | 2.4.1 | `Apache-2.0 OR MIT` | crates.io | https://github.com/Keruspe/async-global-executor | normal/build |
| `async-io` | 2.6.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/smol-rs/async-io | normal/build |
| `async-lock` | 3.5.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/smol-rs/async-lock | normal/build |
| `async-net` | 2.0.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/smol-rs/async-net | normal/build |
| `async-process` | 2.5.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/smol-rs/async-process | normal/build |
| `async-recursion` | 1.2.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/dcchut/async-recursion | normal/build |
| `async-signal` | 0.2.14 | `Apache-2.0 OR MIT` | crates.io | https://github.com/smol-rs/async-signal | normal/build |
| `async-std` | 1.13.2 | `Apache-2.0 OR MIT` | crates.io | https://github.com/async-rs/async-std | normal/build |
| `async-task` | 4.7.1 | `Apache-2.0 OR MIT` | crates.io | https://github.com/smol-rs/async-task | normal/build |
| `async-trait` | 0.1.92 | `MIT OR Apache-2.0` | crates.io | https://github.com/dtolnay/async-trait | normal/build |
| `async_zip` | 0.0.17 | `MIT` | crates.io | https://github.com/Majored/rs-async-zip | normal/build |
| `atomic` | 0.5.3 | `Apache-2.0/MIT` | crates.io | https://github.com/Amanieu/atomic-rs | normal/build |
| `atomic-waker` | 1.1.2 | `Apache-2.0 OR MIT` | crates.io | https://github.com/smol-rs/atomic-waker | normal/build |
| `audio-codec-algorithms` | 0.8.1 | `0BSD OR Apache-2.0` | crates.io | https://github.com/karip/audio-codec-algorithms | normal/build |
| `audioadapter` | 5.0.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/HEnquist/audioadapter-rs | normal/build |
| `audioadapter-buffers` | 5.2.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/HEnquist/audioadapter-buffers-rs | normal/build |
| `audioadapter-sample` | 5.2.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/HEnquist/audioadapter-sample-rs | normal/build |
| `autocfg` | 1.5.1 | `Apache-2.0 OR MIT` | crates.io | https://github.com/cuviper/autocfg | normal/build |
| `av-scenechange` | 0.14.1 | `MIT` | crates.io | https://github.com/rust-av/av-scenechange | normal/build |
| `av1-grain` | 0.2.5 | `BSD-2-Clause` | crates.io | https://github.com/rust-av/av1-grain | normal/build |
| `avif-serialize` | 0.8.9 | `BSD-3-Clause` | crates.io | https://github.com/kornelski/avif-serialize | normal/build |
| `base64` | 0.22.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/marshallpierce/rust-base64 | normal/build |
| `base64` | 0.23.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/marshallpierce/rust-base64 | normal/build |
| `bindgen` | 0.71.1 | `BSD-3-Clause` | crates.io | https://github.com/rust-lang/rust-bindgen | normal/build |
| `bit-set` | 0.10.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/contain-rs/bit-set | normal/build |
| `bit-set` | 0.8.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/contain-rs/bit-set | normal/build |
| `bit-vec` | 0.8.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/contain-rs/bit-vec | normal/build |
| `bit-vec` | 0.9.1 | `Apache-2.0 OR MIT` | crates.io | https://github.com/contain-rs/bit-vec | normal/build |
| `bit_field` | 0.10.4 | `MIT OR Apache-2.0` | crates.io | https://github.com/phil-opp/rust-bit-field | normal/build |
| `bitflags` | 1.3.2 | `MIT/Apache-2.0` | crates.io | https://github.com/bitflags/bitflags | normal/build |
| `bitflags` | 2.13.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/bitflags/bitflags | normal/build |
| `bitstream-io` | 4.10.0 | `MIT/Apache-2.0` | crates.io | https://github.com/tuffy/bitstream-io | normal/build |
| `blade-graphics` | 0.7.1 | `MIT` | crates.io | https://github.com/kvark/blade | normal/build |
| `blade-macros` | 0.3.0 | `MIT` | crates.io | https://github.com/kvark/blade | normal/build |
| `blade-util` | 0.3.0 | `MIT` | crates.io | https://github.com/kvark/blade | normal/build |
| `block` | 0.1.6 | `MIT` | crates.io | http://github.com/SSheldon/rust-block | normal/build |
| `block-buffer` | 0.10.4 | `MIT OR Apache-2.0` | crates.io | https://github.com/RustCrypto/utils | normal/build |
| `block-buffer` | 0.12.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/RustCrypto/utils | normal/build |
| `block-padding` | 0.3.3 | `MIT OR Apache-2.0` | crates.io | https://github.com/RustCrypto/utils | normal/build |
| `block-padding` | 0.4.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/RustCrypto/utils | normal/build |
| `block2` | 0.5.1 | `MIT` | crates.io | https://github.com/madsmtm/objc2 | normal/build |
| `block2` | 0.6.2 | `MIT` | crates.io | https://github.com/madsmtm/objc2 | normal/build |
| `blocking` | 1.7.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/smol-rs/blocking | normal/build |
| `bstr` | 1.14.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/BurntSushi/bstr | normal/build |
| `built` | 0.8.1 | `MIT` | crates.io | https://github.com/lukaslueg/built | normal/build |
| `bumpalo` | 3.20.4 | `MIT OR Apache-2.0` | crates.io | https://github.com/fitzgen/bumpalo | normal/build |
| `bytemuck` | 1.25.2 | `Zlib OR Apache-2.0 OR MIT` | crates.io | https://github.com/Lokathor/bytemuck | normal/build |
| `bytemuck_derive` | 1.12.1 | `Zlib OR Apache-2.0 OR MIT` | crates.io | https://github.com/Lokathor/bytemuck | normal/build |
| `byteorder` | 1.5.1 | `Unlicense OR MIT` | crates.io | https://github.com/BurntSushi/byteorder | normal/build |
| `byteorder-lite` | 0.1.0 | `Unlicense OR MIT` | crates.io | https://github.com/image-rs/byteorder-lite | normal/build |
| `bytes` | 1.12.2 | `MIT` | crates.io | https://github.com/tokio-rs/bytes | normal/build |
| `calloop` | 0.13.0 | `MIT` | crates.io | https://github.com/Smithay/calloop | normal/build |
| `calloop` | 0.14.5 | `MIT` | crates.io | https://github.com/Smithay/calloop | normal/build |
| `calloop-wayland-source` | 0.3.0 | `MIT` | crates.io | https://github.com/smithay/calloop-wayland-source | normal/build |
| `calloop-wayland-source` | 0.4.1 | `MIT` | crates.io | https://github.com/smithay/calloop-wayland-source | normal/build |
| `cbc` | 0.1.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/RustCrypto/block-modes | normal/build |
| `cbc` | 0.2.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/RustCrypto/block-modes | normal/build |
| `cbindgen` | 0.28.0 | `MPL-2.0` | crates.io | https://github.com/mozilla/cbindgen | normal/build |
| `cc` | 1.12.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-lang/cc-rs | normal/build |
| `cexpr` | 0.6.0 | `Apache-2.0/MIT` | crates.io | https://github.com/jethrogb/rust-cexpr | normal/build |
| `cfg-if` | 1.0.5 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-lang/cfg-if | normal/build |
| `cfg_aliases` | 0.2.2 | `MIT` | crates.io | https://github.com/katharostech/cfg_aliases | normal/build |
| `cgl` | 0.3.2 | `MIT / Apache-2.0` | crates.io | https://github.com/servo/cgl-rs | normal/build |
| `chacha20` | 0.10.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/RustCrypto/stream-ciphers | normal/build |
| `cipher` | 0.4.4 | `MIT OR Apache-2.0` | crates.io | https://github.com/RustCrypto/traits | normal/build |
| `cipher` | 0.5.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/RustCrypto/traits | normal/build |
| `clang-sys` | 1.9.1 | `Apache-2.0` | crates.io | https://github.com/KyleMayes/clang-sys | normal/build |
| `clipboard-win` | 5.4.3 | `BSL-1.0` | crates.io | https://github.com/DoumanAsh/clipboard-win | normal/build |
| `cmov` | 0.5.4 | `Apache-2.0 OR MIT` | crates.io | https://github.com/RustCrypto/utils | normal/build |
| `cocoa` | 0.25.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/servo/core-foundation-rs | normal/build |
| `cocoa` | 0.26.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/servo/core-foundation-rs | normal/build |
| `cocoa-foundation` | 0.1.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/servo/core-foundation-rs | normal/build |
| `cocoa-foundation` | 0.2.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/servo/core-foundation-rs | normal/build |
| `codespan-reporting` | 0.12.0 | `Apache-2.0` | crates.io | https://github.com/brendanzab/codespan | normal/build |
| `codespan-reporting` | 0.13.1 | `Apache-2.0` | crates.io | https://github.com/brendanzab/codespan | normal/build |
| `color` | 0.3.3 | `Apache-2.0 OR MIT` | crates.io | https://github.com/linebender/color | normal/build |
| `color_quant` | 1.1.0 | `MIT` | crates.io | https://github.com/image-rs/color_quant.git | normal/build |
| `combine` | 4.6.9 | `MIT` | crates.io | https://github.com/Marwes/combine | normal/build |
| `command-fds` | 0.3.3 | `Apache-2.0` | crates.io | https://github.com/google/command-fds/ | normal/build |
| `compression-codecs` | 0.4.49 | `MIT OR Apache-2.0` | crates.io | https://github.com/Nullus157/async-compression | normal/build |
| `compression-core` | 0.4.34 | `MIT OR Apache-2.0` | crates.io | https://github.com/Nullus157/async-compression | normal/build |
| `concurrent-queue` | 2.5.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/smol-rs/concurrent-queue | normal/build |
| `const-oid` | 0.10.3 | `Apache-2.0 OR MIT` | crates.io | https://github.com/RustCrypto/formats | normal/build |
| `const-random` | 0.1.20 | `MIT OR Apache-2.0` | crates.io | https://github.com/tkaitchuck/constrandom | normal/build |
| `const-random-macro` | 0.1.18 | `MIT OR Apache-2.0` | crates.io | https://github.com/tkaitchuck/constrandom | normal/build |
| `constant_time_eq` | 0.6.2 | `CC0-1.0 OR MIT-0 OR Apache-2.0` | crates.io | https://codeberg.org/cesarb/constant_time_eq | normal/build |
| `convert_case` | 0.4.0 | `MIT` | crates.io | https://github.com/rutrum/convert-case | normal/build |
| `core-foundation` | 0.10.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/servo/core-foundation-rs | normal/build |
| `core-foundation` | 0.9.4 | `MIT OR Apache-2.0` | crates.io | https://github.com/servo/core-foundation-rs | normal/build |
| `core-foundation-sys` | 0.8.7 | `MIT OR Apache-2.0` | crates.io | https://github.com/servo/core-foundation-rs | normal/build |
| `core-graphics` | 0.23.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/servo/core-foundation-rs | normal/build |
| `core-graphics` | 0.24.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/servo/core-foundation-rs | normal/build |
| `core-graphics-helmer-fork` | 0.24.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/servo/core-foundation-rs | normal/build |
| `core-graphics-types` | 0.1.3 | `MIT OR Apache-2.0` | crates.io | https://github.com/servo/core-foundation-rs | normal/build |
| `core-graphics-types` | 0.2.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/servo/core-foundation-rs | normal/build |
| `core-graphics2` | 0.4.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-media/apple-media-rs | normal/build |
| `core-text` | 21.0.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/servo/core-foundation-rs | normal/build |
| `core-video` | 0.4.3 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-media/apple-media-rs | normal/build |
| `core_detect` | 1.0.0 | `MIT/Apache-2.0` | crates.io | https://github.com/thomcc/core_detect | normal/build |
| `core_maths` | 0.1.1 | `MIT` | crates.io | https://github.com/robertbastian/core_maths | normal/build |
| `coreaudio-rs` | 0.14.2 | `MIT/Apache-2.0` | crates.io | https://github.com/RustAudio/coreaudio-rs.git | normal/build |
| `cosmic-text` | 0.14.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/pop-os/cosmic-text | normal/build |
| `cosmic-text` | 0.19.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/pop-os/cosmic-text | normal/build |
| `cpal` | 0.18.2 | `Apache-2.0` | crates.io | https://github.com/RustAudio/cpal | normal/build |
| `cpubits` | 0.1.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/RustCrypto/utils | normal/build |
| `cpufeatures` | 0.2.17 | `MIT OR Apache-2.0` | crates.io | https://github.com/RustCrypto/utils | normal/build |
| `cpufeatures` | 0.3.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/RustCrypto/utils | normal/build |
| `crc32fast` | 1.5.6 | `MIT OR Apache-2.0` | crates.io | https://github.com/srijs/rust-crc32fast | normal/build |
| `crossbeam-deque` | 0.8.8 | `MIT OR Apache-2.0` | crates.io | https://github.com/crossbeam-rs/crossbeam | normal/build |
| `crossbeam-epoch` | 0.9.21 | `MIT OR Apache-2.0` | crates.io | https://github.com/crossbeam-rs/crossbeam | normal/build |
| `crossbeam-queue` | 0.3.14 | `MIT OR Apache-2.0` | crates.io | https://github.com/crossbeam-rs/crossbeam | normal/build |
| `crossbeam-utils` | 0.8.23 | `MIT OR Apache-2.0` | crates.io | https://github.com/crossbeam-rs/crossbeam | normal/build |
| `crunchy` | 0.2.4 | `MIT` | crates.io | https://github.com/eira-fransham/crunchy | normal/build |
| `crypto-common` | 0.1.7 | `MIT OR Apache-2.0` | crates.io | https://github.com/RustCrypto/traits | normal/build |
| `crypto-common` | 0.2.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/RustCrypto/traits | normal/build |
| `ctor` | 0.4.3 | `Apache-2.0 OR MIT` | crates.io | https://github.com/mmastrac/rust-ctor | normal/build |
| `ctor-proc-macro` | 0.0.6 | `Apache-2.0 OR MIT` | crates.io | https://github.com/mmastrac/rust-ctor | normal/build |
| `ctutils` | 0.4.8 | `Apache-2.0 OR MIT` | crates.io | https://github.com/RustCrypto/utils | normal/build |
| `cursor-icon` | 1.2.0 | `MIT OR Apache-2.0 OR Zlib` | crates.io | https://github.com/rust-windowing/cursor-icon | normal/build |
| `dasp_sample` | 0.11.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/rustaudio/sample.git | normal/build |
| `data-url` | 0.3.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/servo/rust-url | normal/build |
| `deflate64` | 0.1.12 | `MIT` | crates.io | https://github.com/anatawa12/deflate64-rs | normal/build |
| `derive_more` | 0.99.20 | `MIT` | crates.io | https://github.com/JelteF/derive_more | normal/build |
| `digest` | 0.10.7 | `MIT OR Apache-2.0` | crates.io | https://github.com/RustCrypto/traits | normal/build |
| `digest` | 0.11.3 | `MIT OR Apache-2.0` | crates.io | https://github.com/RustCrypto/traits | normal/build |
| `dirs` | 4.0.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/soc/dirs-rs | normal/build |
| `dirs` | 5.0.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/soc/dirs-rs | normal/build |
| `dirs-sys` | 0.3.7 | `MIT OR Apache-2.0` | crates.io | https://github.com/dirs-dev/dirs-sys-rs | normal/build |
| `dirs-sys` | 0.4.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/dirs-dev/dirs-sys-rs | normal/build |
| `dispatch` | 0.2.0 | `MIT` | crates.io | http://github.com/SSheldon/rust-dispatch | normal/build |
| `dispatch2` | 0.3.1 | `Zlib OR Apache-2.0 OR MIT` | crates.io | https://github.com/madsmtm/objc2 | normal/build |
| `displaydoc` | 0.2.7 | `MIT OR Apache-2.0` | crates.io | https://github.com/yaahc/displaydoc | normal/build |
| `dlib` | 0.5.3 | `MIT` | crates.io | https://github.com/elinorbgr/dlib | normal/build |
| `document-features` | 0.2.12 | `MIT OR Apache-2.0` | crates.io | https://github.com/slint-ui/document-features | normal/build |
| `downcast-rs` | 1.2.1 | `MIT/Apache-2.0` | crates.io | https://github.com/marcianx/downcast-rs | normal/build |
| `dpi` | 0.1.2 | `Apache-2.0 AND MIT` | crates.io | https://github.com/rust-windowing/winit | normal/build |
| `dtor` | 0.0.6 | `Apache-2.0 OR MIT` | crates.io | https://github.com/mmastrac/rust-ctor | normal/build |
| `dtor-proc-macro` | 0.0.5 | `Apache-2.0 OR MIT` | crates.io | https://github.com/mmastrac/rust-ctor | normal/build |
| `dunce` | 1.0.5 | `CC0-1.0 OR MIT-0 OR Apache-2.0` | crates.io | https://gitlab.com/kornelski/dunce | normal/build |
| `dwrote` | 0.11.5 | `MPL-2.0` | crates.io | https://github.com/servo/dwrote-rs | normal/build |
| `dyn-clone` | 1.0.20 | `MIT OR Apache-2.0` | crates.io | https://github.com/dtolnay/dyn-clone | normal/build |
| `ecolor` | 0.38.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/emilk/egui | normal/build |
| `egui` | 0.38.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/emilk/egui | normal/build |
| `egui-wgpu` | 0.38.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/emilk/egui/tree/main/crates/egui-wgpu | normal/build |
| `egui-winit` | 0.38.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/emilk/egui/tree/main/crates/egui-winit | normal/build |
| `either` | 1.19.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/rayon-rs/either | normal/build |
| `emath` | 0.38.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/emilk/egui/tree/main/crates/emath | normal/build |
| `embed-resource` | 3.0.12 | `MIT` | crates.io | https://github.com/nabijaczleweli/rust-embed-resource | normal/build |
| `encoding_rs` | 0.8.44 | `(Apache-2.0 OR MIT) AND BSD-3-Clause` | crates.io | https://github.com/hsivonen/encoding_rs | normal/build |
| `endi` | 1.1.1 | `MIT` | crates.io | https://github.com/zeenix/endi | normal/build |
| `enumflags2` | 0.7.12 | `MIT OR Apache-2.0` | crates.io | https://github.com/meithecatte/enumflags2 | normal/build |
| `enumflags2_derive` | 0.7.12 | `MIT OR Apache-2.0` | crates.io | https://github.com/meithecatte/enumflags2 | normal/build |
| `epaint` | 0.38.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/emilk/egui/tree/main/crates/epaint | normal/build |
| `epaint_default_fonts` | 0.38.0 | `(MIT OR Apache-2.0) AND OFL-1.1 AND Ubuntu-font-1.0` | crates.io | https://github.com/emilk/egui/tree/main/crates/epaint_default_fonts | normal/build |
| `equator` | 0.4.2 | `MIT` | crates.io | https://github.com/sarah-ek/equator/ | normal/build |
| `equator-macro` | 0.4.2 | `MIT` | crates.io | https://github.com/sarah-ek/equator/ | normal/build |
| `equivalent` | 1.0.3 | `Apache-2.0 OR MIT` | crates.io | https://github.com/indexmap-rs/equivalent | normal/build |
| `erased-serde` | 0.4.11 | `MIT OR Apache-2.0` | crates.io | https://github.com/dtolnay/erased-serde | normal/build |
| `errno` | 0.3.15 | `MIT OR Apache-2.0` | crates.io | https://github.com/lambda-fairy/rust-errno | normal/build |
| `error-code` | 3.4.0 | `BSL-1.0` | crates.io | https://github.com/DoumanAsh/error-code | normal/build |
| `etagere` | 0.2.15 | `MIT/Apache-2.0` | crates.io | https://github.com/nical/etagere | normal/build |
| `euclid` | 0.22.14 | `MIT OR Apache-2.0` | crates.io | https://github.com/servo/euclid | normal/build |
| `event-listener` | 2.5.3 | `Apache-2.0 OR MIT` | crates.io | https://github.com/smol-rs/event-listener | normal/build |
| `event-listener` | 5.4.2 | `Apache-2.0 OR MIT` | crates.io | https://github.com/smol-rs/event-listener | normal/build |
| `event-listener-strategy` | 0.5.4 | `Apache-2.0 OR MIT` | crates.io | https://github.com/smol-rs/event-listener-strategy | normal/build |
| `exr` | 1.74.3 | `BSD-3-Clause` | crates.io | https://github.com/johannesvollmer/exrs | normal/build |
| `extended` | 0.1.0 | `MIT` | crates.io | https://github.com/depp/extended-rs | normal/build |
| `fallible-iterator` | 0.3.0 | `MIT/Apache-2.0` | crates.io | https://github.com/sfackler/rust-fallible-iterator | normal/build |
| `fallible-streaming-iterator` | 0.1.9 | `MIT/Apache-2.0` | crates.io | https://github.com/sfackler/fallible-streaming-iterator | normal/build |
| `fastrand` | 1.9.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/smol-rs/fastrand | normal/build |
| `fastrand` | 2.5.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/smol-rs/fastrand | normal/build |
| `fax` | 0.2.7 | `MIT` | crates.io | https://github.com/pdf-rs/fax | normal/build |
| `fdeflate` | 0.3.7 | `MIT OR Apache-2.0` | crates.io | https://github.com/image-rs/fdeflate | normal/build |
| `fearless_simd` | 1.3.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/linebender/fearless_simd | normal/build |
| `fearless_simd_macros` | 0.1.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/linebender/fearless_simd | normal/build |
| `ffmpeg-sidecar` | 2.7.1 | `MIT` | crates.io | https://github.com/nathanbabcock/ffmpeg-sidecar | normal/build |
| `filedescriptor` | 0.8.3 | `MIT` | crates.io | https://github.com/wezterm/wezterm | normal/build |
| `filetime` | 0.2.30 | `MIT/Apache-2.0` | crates.io | https://github.com/alexcrichton/filetime | normal/build |
| `find-msvc-tools` | 0.1.16 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-lang/cc-rs | normal/build |
| `fixedbitset` | 0.5.9 | `MIT OR Apache-2.0` | crates.io | https://github.com/petgraph/fixedbitset | normal/build |
| `flate2` | 1.1.11 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-lang/flate2-rs | normal/build |
| `float-cmp` | 0.9.0 | `MIT` | crates.io | https://github.com/mikedilger/float-cmp | normal/build |
| `float-ord` | 0.3.2 | `MIT / Apache-2.0` | crates.io | https://github.com/notriddle/rust-float-ord | normal/build |
| `float_next_after` | 1.0.0 | `MIT` | crates.io | https://gitlab.com/bronsonbdevost/next_afterf | normal/build |
| `flume` | 0.11.1 | `Apache-2.0/MIT` | crates.io | https://github.com/zesterer/flume | normal/build |
| `fnv` | 1.0.7 | `Apache-2.0 / MIT` | crates.io | https://github.com/servo/rust-fnv | normal/build |
| `foldhash` | 0.1.5 | `Zlib` | crates.io | https://github.com/orlp/foldhash | normal/build |
| `foldhash` | 0.2.0 | `Zlib` | crates.io | https://github.com/orlp/foldhash | normal/build |
| `font-types` | 0.11.3 | `MIT OR Apache-2.0` | crates.io | https://github.com/googlefonts/fontations | normal/build |
| `font-types` | 0.12.7 | `MIT OR Apache-2.0` | crates.io | https://github.com/googlefonts/fontations | normal/build |
| `fontconfig-parser` | 0.5.8 | `MIT` | crates.io | https://github.com/Riey/fontconfig-parser | normal/build |
| `fontdb` | 0.16.2 | `MIT` | crates.io | https://github.com/RazrFalcon/fontdb | normal/build |
| `fontdb` | 0.23.0 | `MIT` | crates.io | https://github.com/RazrFalcon/fontdb | normal/build |
| `foreign-types` | 0.5.0 | `MIT/Apache-2.0` | crates.io | https://github.com/sfackler/foreign-types | normal/build |
| `foreign-types-macros` | 0.2.4 | `MIT/Apache-2.0` | crates.io | https://github.com/sfackler/foreign-types | normal/build |
| `foreign-types-shared` | 0.3.1 | `MIT/Apache-2.0` | crates.io | https://github.com/sfackler/foreign-types | normal/build |
| `form_urlencoded` | 1.2.3 | `MIT OR Apache-2.0` | crates.io | https://github.com/servo/rust-url | normal/build |
| `freetype-sys` | 0.20.1 | `MIT` | crates.io | https://github.com/PistonDevelopers/freetype-sys.git | normal/build |
| `futf` | 0.1.5 | `MIT / Apache-2.0` | crates.io | https://github.com/servo/futf | normal/build |
| `futures` | 0.3.34 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-lang/futures-rs | normal/build |
| `futures-channel` | 0.3.34 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-lang/futures-rs | normal/build |
| `futures-core` | 0.3.34 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-lang/futures-rs | normal/build |
| `futures-executor` | 0.3.34 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-lang/futures-rs | normal/build |
| `futures-io` | 0.3.34 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-lang/futures-rs | normal/build |
| `futures-lite` | 1.13.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/smol-rs/futures-lite | normal/build |
| `futures-lite` | 2.7.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/smol-rs/futures-lite | normal/build |
| `futures-macro` | 0.3.34 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-lang/futures-rs | normal/build |
| `futures-sink` | 0.3.34 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-lang/futures-rs | normal/build |
| `futures-task` | 0.3.34 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-lang/futures-rs | normal/build |
| `futures-util` | 0.3.34 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-lang/futures-rs | normal/build |
| `generic-array` | 0.14.7 | `MIT` | crates.io | https://github.com/fizyk20/generic-array.git | normal/build |
| `gethostname` | 1.1.0 | `Apache-2.0` | crates.io | https://codeberg.org/swsnr/gethostname.rs.git | normal/build |
| `getrandom` | 0.2.17 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-random/getrandom | normal/build |
| `getrandom` | 0.3.4 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-random/getrandom | normal/build |
| `getrandom` | 0.4.3 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-random/getrandom | normal/build |
| `gif` | 0.14.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/image-rs/image-gif | normal/build |
| `gl_generator` | 0.14.0 | `Apache-2.0` | crates.io | https://github.com/brendanzab/gl-rs/ | normal/build |
| `glifo` | 0.5.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/linebender/vello | normal/build |
| `glob` | 0.3.4 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-lang/glob | normal/build |
| `globset` | 0.4.22 | `Unlicense OR MIT` | crates.io | https://github.com/BurntSushi/ripgrep/tree/master/crates/globset | normal/build |
| `gloo-timers` | 0.3.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/rustwasm/gloo/tree/master/crates/timers | normal/build |
| `glow` | 0.16.0 | `MIT OR Apache-2.0 OR Zlib` | crates.io | https://github.com/grovesNL/glow | normal/build |
| `glow` | 0.17.0 | `MIT OR Apache-2.0 OR Zlib` | crates.io | https://github.com/grovesNL/glow | normal/build |
| `glutin_wgl_sys` | 0.6.1 | `Apache-2.0` | crates.io | https://github.com/rust-windowing/glutin | normal/build |
| `gpu-alloc` | 0.6.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/zakarumych/gpu-alloc | normal/build |
| `gpu-alloc-ash` | 0.7.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/zakarumych/gpu-alloc | normal/build |
| `gpu-alloc-types` | 0.3.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/zakarumych/gpu-alloc | normal/build |
| `gpu-allocator` | 0.28.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/Traverse-Research/gpu-allocator | normal/build |
| `gpui` | 0.2.2 | `Apache-2.0` | crates.io | https://github.com/zed-industries/zed | normal/build |
| `gpui-macros` | 0.2.2 | `Apache-2.0` | crates.io |  | normal/build |
| `gpui_collections` | 0.2.2 | `Apache-2.0` | crates.io |  | normal/build |
| `gpui_derive_refineable` | 0.2.2 | `Apache-2.0` | crates.io |  | normal/build |
| `gpui_http_client` | 0.2.2 | `Apache-2.0` | crates.io |  | normal/build |
| `gpui_media` | 0.2.2 | `Apache-2.0` | crates.io |  | normal/build |
| `gpui_perf` | 0.2.2 | `Apache-2.0` | crates.io |  | normal/build |
| `gpui_refineable` | 0.2.2 | `Apache-2.0` | crates.io |  | normal/build |
| `gpui_semantic_version` | 0.2.2 | `Apache-2.0` | crates.io |  | normal/build |
| `gpui_sum_tree` | 0.2.2 | `Apache-2.0` | crates.io |  | normal/build |
| `gpui_util` | 0.2.2 | `Apache-2.0` | crates.io |  | normal/build |
| `gpui_util_macros` | 0.2.2 | `Apache-2.0` | crates.io |  | normal/build |
| `grid` | 0.18.0 | `MIT` | crates.io | https://github.com/becheran/grid | normal/build |
| `guillotiere` | 0.7.0 | `MIT/Apache-2.0` | crates.io | https://github.com/nical/guillotiere | normal/build |
| `h2` | 0.4.21 | `MIT` | crates.io | https://github.com/hyperium/h2 | normal/build |
| `half` | 2.7.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/VoidStarKat/half-rs | normal/build |
| `harfrust` | 0.15.0 | `MIT` | crates.io | https://github.com/harfbuzz/harfrust | normal/build |
| `harfrust` | 0.5.2 | `MIT` | crates.io | https://github.com/harfbuzz/harfrust | normal/build |
| `hashbrown` | 0.14.5 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-lang/hashbrown | normal/build |
| `hashbrown` | 0.15.5 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-lang/hashbrown | normal/build |
| `hashbrown` | 0.16.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-lang/hashbrown | normal/build |
| `hashbrown` | 0.17.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-lang/hashbrown | normal/build |
| `hashlink` | 0.12.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/djc/hashlink | normal/build |
| `heck` | 0.4.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/withoutboats/heck | normal/build |
| `heck` | 0.5.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/withoutboats/heck | normal/build |
| `hermit-abi` | 0.5.3 | `MIT OR Apache-2.0` | crates.io | https://github.com/hermit-os/hermit-rs | normal/build |
| `hex` | 0.4.3 | `MIT OR Apache-2.0` | crates.io | https://github.com/KokaKiwi/rust-hex | normal/build |
| `hexf-parse` | 0.2.1 | `CC0-1.0` | crates.io | https://github.com/lifthrasiir/hexf | normal/build |
| `hidden-trait` | 0.1.2 | `MIT` | crates.io | https://github.com/kvark/hidden-trait | normal/build |
| `hkdf` | 0.12.4 | `MIT OR Apache-2.0` | crates.io | https://github.com/RustCrypto/KDFs/ | normal/build |
| `hkdf` | 0.13.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/RustCrypto/KDFs/ | normal/build |
| `hmac` | 0.12.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/RustCrypto/MACs | normal/build |
| `hmac` | 0.13.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/RustCrypto/MACs | normal/build |
| `home` | 0.5.12 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-lang/cargo | normal/build |
| `http` | 1.6.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/hyperium/http | normal/build |
| `http-body` | 1.1.0 | `MIT` | crates.io | https://github.com/hyperium/http-body | normal/build |
| `http-body-util` | 0.1.5 | `MIT` | crates.io | https://github.com/hyperium/http-body | normal/build |
| `httparse` | 1.10.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/seanmonstar/httparse | normal/build |
| `hybrid-array` | 0.4.15 | `MIT OR Apache-2.0` | crates.io | https://github.com/RustCrypto/hybrid-array | normal/build |
| `hyper` | 1.13.0 | `MIT` | crates.io | https://github.com/hyperium/hyper | normal/build |
| `hyper-rustls` | 0.27.10 | `Apache-2.0 OR ISC OR MIT` | crates.io | https://github.com/rustls/hyper-rustls | normal/build |
| `hyper-util` | 0.1.21 | `MIT` | crates.io | https://github.com/hyperium/hyper-util | normal/build |
| `icu_collections` | 2.4.0 | `Unicode-3.0` | crates.io | https://github.com/unicode-org/icu4x | normal/build |
| `icu_locale_core` | 2.4.0 | `Unicode-3.0` | crates.io | https://github.com/unicode-org/icu4x | normal/build |
| `icu_normalizer` | 2.4.0 | `Unicode-3.0` | crates.io | https://github.com/unicode-org/icu4x | normal/build |
| `icu_normalizer_data` | 2.4.0 | `Unicode-3.0` | crates.io | https://github.com/unicode-org/icu4x | normal/build |
| `icu_properties` | 2.4.0 | `Unicode-3.0` | crates.io | https://github.com/unicode-org/icu4x | normal/build |
| `icu_properties_data` | 2.4.0 | `Unicode-3.0` | crates.io | https://github.com/unicode-org/icu4x | normal/build |
| `icu_provider` | 2.4.0 | `Unicode-3.0` | crates.io | https://github.com/unicode-org/icu4x | normal/build |
| `idna` | 1.1.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/servo/rust-url/ | normal/build |
| `idna_adapter` | 1.2.2 | `Apache-2.0 OR MIT` | crates.io | https://github.com/hsivonen/idna_adapter | normal/build |
| `image` | 0.25.10 | `MIT OR Apache-2.0` | crates.io | https://github.com/image-rs/image | normal/build |
| `image-webp` | 0.2.5 | `MIT OR Apache-2.0` | crates.io | https://github.com/image-rs/image-webp | normal/build |
| `imagesize` | 0.13.0 | `MIT` | crates.io | https://github.com/Roughsketch/imagesize | normal/build |
| `imgref` | 1.12.3 | `CC0-1.0 OR Apache-2.0` | crates.io | https://github.com/kornelski/imgref | normal/build |
| `indexmap` | 2.14.2 | `Apache-2.0 OR MIT` | crates.io | https://github.com/indexmap-rs/indexmap | normal/build |
| `inout` | 0.1.4 | `MIT OR Apache-2.0` | crates.io | https://github.com/RustCrypto/utils | normal/build |
| `inout` | 0.2.6 | `MIT OR Apache-2.0` | crates.io | https://github.com/RustCrypto/utils | normal/build |
| `instant` | 0.1.13 | `BSD-3-Clause` | crates.io | https://github.com/sebcrozet/instant | normal/build |
| `interpolate_name` | 0.2.4 | `MIT` | crates.io | https://github.com/lu-zero/interpolate_name | normal/build |
| `inventory` | 0.3.25 | `MIT OR Apache-2.0` | crates.io | https://github.com/dtolnay/inventory | normal/build |
| `io-surface` | 0.16.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/servo/core-foundation-rs | normal/build |
| `ipnet` | 2.12.3 | `MIT OR Apache-2.0` | crates.io | https://github.com/krisprice/ipnet | normal/build |
| `is-docker` | 0.2.0 | `MIT` | crates.io | https://github.com/TheLarkInn/is-docker | normal/build |
| `is-wsl` | 0.4.0 | `MIT` | crates.io | https://github.com/TheLarkInn/is-wsl | normal/build |
| `itertools` | 0.13.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-itertools/itertools | normal/build |
| `itertools` | 0.14.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-itertools/itertools | normal/build |
| `itertools` | 0.15.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-itertools/itertools | normal/build |
| `itoa` | 1.0.19 | `MIT OR Apache-2.0` | crates.io | https://github.com/dtolnay/itoa | normal/build |
| `jni` | 0.22.4 | `MIT OR Apache-2.0` | crates.io | https://github.com/jni-rs/jni-rs | normal/build |
| `jni-macros` | 0.22.4 | `MIT OR Apache-2.0` | crates.io | https://github.com/jni-rs/jni-rs | normal/build |
| `jni-sys` | 0.3.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/jni-rs/jni-sys | normal/build |
| `jni-sys` | 0.4.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/jni-rs/jni-sys | normal/build |
| `jni-sys-macros` | 0.4.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/jni-rs/jni-sys | normal/build |
| `jobserver` | 0.1.35 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-lang/jobserver-rs | normal/build |
| `js-sys` | 0.3.107 | `MIT OR Apache-2.0` | crates.io | https://github.com/wasm-bindgen/wasm-bindgen/tree/master/crates/js-sys | normal/build |
| `keyring` | 4.2.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/open-source-cooperative/keyring-rs | normal/build |
| `keyring-core` | 1.1.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/open-source-cooperative/keyring-core.git | normal/build |
| `khronos-egl` | 6.0.0 | `MIT/Apache-2.0` | crates.io | https://github.com/timothee-haudebourg/khronos-egl | normal/build |
| `khronos_api` | 3.1.0 | `Apache-2.0` | crates.io | https://github.com/brendanzab/gl-rs/ | normal/build |
| `kurbo` | 0.11.3 | `Apache-2.0 OR MIT` | crates.io | https://github.com/linebender/kurbo | normal/build |
| `kurbo` | 0.13.1 | `Apache-2.0 OR MIT` | crates.io | https://github.com/linebender/kurbo | normal/build |
| `kv-log-macro` | 1.0.7 | `MIT OR Apache-2.0` | crates.io | https://github.com/yoshuawuyts/kv-log-macro | normal/build |
| `lazy_static` | 1.5.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-lang-nursery/lazy-static.rs | normal/build |
| `leak` | 0.1.2 | `Apache-2.0 OR MIT` | crates.io | https://github.com/jmesmon/leak.git | normal/build |
| `leaky-cow` | 0.1.1 | `MIT / Apache-2.0` | crates.io | https://github.com/notriddle/rust-leaky-cow | normal/build |
| `lebe` | 0.5.3 | `BSD-3-Clause` | crates.io | https://github.com/johannesvollmer/lebe | normal/build |
| `libc` | 0.2.191 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-lang/libc | normal/build |
| `libfuzzer-sys` | 0.4.13 | `(MIT OR Apache-2.0) AND NCSA` | crates.io | https://github.com/rust-fuzz/libfuzzer | normal/build |
| `libloading` | 0.8.9 | `ISC` | crates.io | https://github.com/nagisa/rust_libloading/ | normal/build |
| `libm` | 0.2.16 | `MIT` | crates.io | https://github.com/rust-lang/compiler-builtins | normal/build |
| `libredox` | 0.1.25 | `MIT` | crates.io | https://gitlab.redox-os.org/redox-os/libredox.git | normal/build |
| `libsqlite3-sys` | 0.40.0 | `MIT` | crates.io | https://github.com/rusqlite/rusqlite | normal/build |
| `linebender_resource_handle` | 0.1.1 | `Apache-2.0 OR MIT` | crates.io | https://github.com/linebender/raw_resource_handle | normal/build |
| `linux-raw-sys` | 0.12.1 | `Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT` | crates.io | https://github.com/sunfishcode/linux-raw-sys | normal/build |
| `linux-raw-sys` | 0.4.15 | `Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT` | crates.io | https://github.com/sunfishcode/linux-raw-sys | normal/build |
| `litemap` | 0.8.3 | `Unicode-3.0` | crates.io | https://github.com/unicode-org/icu4x | normal/build |
| `litrs` | 1.1.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/LukasKalbertodt/litrs | normal/build |
| `lock_api` | 0.4.14 | `MIT OR Apache-2.0` | crates.io | https://github.com/Amanieu/parking_lot | normal/build |
| `log` | 0.4.35 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-lang/log | normal/build |
| `loop9` | 0.1.5 | `MIT` | crates.io | https://gitlab.com/kornelski/loop9.git | normal/build |
| `lru-slab` | 0.1.3 | `MIT OR Apache-2.0 OR Zlib` | crates.io | https://github.com/Ralith/lru-slab | normal/build |
| `lyon` | 1.0.19 | `MIT OR Apache-2.0` | crates.io | https://github.com/nical/lyon | normal/build |
| `lyon_algorithms` | 1.0.22 | `MIT OR Apache-2.0` | crates.io | https://github.com/nical/lyon | normal/build |
| `lyon_geom` | 1.0.20 | `MIT OR Apache-2.0` | crates.io | https://github.com/nical/lyon | normal/build |
| `lyon_path` | 1.0.19 | `MIT OR Apache-2.0` | crates.io | https://github.com/nical/lyon | normal/build |
| `lyon_tessellation` | 1.0.23 | `MIT OR Apache-2.0` | crates.io | https://github.com/nical/lyon | normal/build |
| `lzma-sys` | 0.1.20 | `MIT/Apache-2.0` | crates.io | https://github.com/alexcrichton/xz2-rs | normal/build |
| `mac` | 0.1.1 | `MIT/Apache-2.0` | crates.io | https://github.com/reem/rust-mac.git | normal/build |
| `mach2` | 0.6.0 | `BSD-2-Clause OR MIT OR Apache-2.0` | crates.io | https://github.com/JohnTitor/mach2 | normal/build |
| `malloc_buf` | 0.0.6 | `MIT` | crates.io | https://github.com/SSheldon/malloc_buf | normal/build |
| `maybe-rayon` | 0.1.1 | `MIT` | crates.io | https://github.com/shssoichiro/maybe-rayon | normal/build |
| `md-5` | 0.10.6 | `MIT OR Apache-2.0` | crates.io | https://github.com/RustCrypto/hashes | normal/build |
| `memchr` | 2.8.3 | `Unlicense OR MIT` | crates.io | https://github.com/BurntSushi/memchr | normal/build |
| `memmap2` | 0.9.12 | `MIT OR Apache-2.0` | crates.io | https://github.com/RazrFalcon/memmap2-rs | normal/build |
| `memoffset` | 0.9.1 | `MIT` | crates.io | https://github.com/Gilnaa/memoffset | normal/build |
| `metal` | 0.29.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/gfx-rs/metal-rs | normal/build |
| `mime` | 0.3.18 | `MIT OR Apache-2.0` | crates.io | https://github.com/hyperium/mime | normal/build |
| `mime_guess` | 2.0.5 | `MIT` | crates.io | https://github.com/abonander/mime_guess | normal/build |
| `minimal-lexical` | 0.2.1 | `MIT/Apache-2.0` | crates.io | https://github.com/Alexhuszagh/minimal-lexical | normal/build |
| `miniz_oxide` | 0.8.9 | `MIT OR Zlib OR Apache-2.0` | crates.io | https://github.com/Frommi/miniz_oxide/tree/master/miniz_oxide | normal/build |
| `miniz_oxide` | 0.9.1 | `MIT OR Zlib OR Apache-2.0` | crates.io | https://github.com/Frommi/miniz_oxide/tree/master/miniz_oxide | normal/build |
| `mint` | 0.5.9 | `MIT` | crates.io | https://github.com/kvark/mint | normal/build |
| `mio` | 1.2.5 | `MIT` | crates.io | https://github.com/tokio-rs/mio | normal/build |
| `moxcms` | 0.8.1 | `BSD-3-Clause OR Apache-2.0` | crates.io | https://github.com/awxkee/moxcms.git | normal/build |
| `mpris-server` | 0.11.0 | `MPL-2.0` | crates.io | https://github.com/SeaDve/mpris-server | normal/build |
| `multiversion` | 0.8.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/calebzulawski/multiversion | normal/build |
| `multiversion-macros` | 0.8.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/calebzulawski/multiversion | normal/build |
| `multiversion_no_op` | 1.0.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/hsivonen/multiversion_no_op | normal/build |
| `naga` | 25.0.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/gfx-rs/wgpu/tree/trunk/naga | normal/build |
| `naga` | 30.0.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/gfx-rs/wgpu | normal/build |
| `naga-types` | 30.0.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/gfx-rs/wgpu | normal/build |
| `nanorand` | 0.7.0 | `Zlib` | crates.io | https://github.com/Absolucy/nanorand-rs | normal/build |
| `ndk` | 0.9.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-mobile/ndk | normal/build |
| `ndk-context` | 0.1.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-windowing/android-ndk-rs | normal/build |
| `ndk-sys` | 0.6.0+11769913 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-mobile/ndk | normal/build |
| `new_debug_unreachable` | 1.0.6 | `MIT` | crates.io | https://github.com/mbrubeck/rust-debug-unreachable | normal/build |
| `nix` | 0.29.0 | `MIT` | crates.io | https://github.com/nix-rust/nix | normal/build |
| `nix` | 0.31.4 | `MIT` | crates.io | https://github.com/nix-rust/nix | normal/build |
| `nix` | 0.32.0 | `MIT` | crates.io | https://github.com/nix-rust/nix | normal/build |
| `no_std_io2` | 0.9.4 | `Apache-2.0 OR MIT` | crates.io | https://github.com/wcampbell0x2a/no-std-io2 | normal/build |
| `nohash-hasher` | 0.2.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/paritytech/nohash-hasher | normal/build |
| `nom` | 7.1.3 | `MIT` | crates.io | https://github.com/Geal/nom | normal/build |
| `nom` | 8.0.0 | `MIT` | crates.io | https://github.com/rust-bakery/nom | normal/build |
| `noop_proc_macro` | 0.3.0 | `MIT` | crates.io | https://github.com/lu-zero/noop_proc_macro | normal/build |
| `ntapi` | 0.4.3 | `Apache-2.0 OR MIT` | crates.io | https://github.com/MSxDOS/ntapi | normal/build |
| `num` | 0.4.3 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-num/num | normal/build |
| `num-bigint` | 0.4.8 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-num/num-bigint | normal/build |
| `num-bigint-dig` | 0.8.6 | `MIT/Apache-2.0` | crates.io | https://github.com/dignifiedquire/num-bigint | normal/build |
| `num-complex` | 0.4.6 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-num/num-complex | normal/build |
| `num-derive` | 0.4.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-num/num-derive | normal/build |
| `num-integer` | 0.1.47 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-num/num-integer | normal/build |
| `num-iter` | 0.1.46 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-num/num-iter | normal/build |
| `num-rational` | 0.4.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-num/num-rational | normal/build |
| `num-traits` | 0.2.19 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-num/num-traits | normal/build |
| `num_cpus` | 1.17.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/seanmonstar/num_cpus | normal/build |
| `num_enum` | 0.7.6 | `BSD-3-Clause OR MIT OR Apache-2.0` | crates.io | https://github.com/illicitonion/num_enum | normal/build |
| `num_enum_derive` | 0.7.6 | `BSD-3-Clause OR MIT OR Apache-2.0` | crates.io | https://github.com/illicitonion/num_enum | normal/build |
| `objc` | 0.2.7 | `MIT` | crates.io | http://github.com/SSheldon/rust-objc | normal/build |
| `objc-foundation` | 0.1.1 | `MIT` | crates.io | http://github.com/SSheldon/rust-objc-foundation | normal/build |
| `objc-sys` | 0.3.5 | `MIT` | crates.io | https://github.com/madsmtm/objc2 | normal/build |
| `objc2` | 0.5.3 | `MIT` | crates.io | https://github.com/madsmtm/objc2 | normal/build |
| `objc2` | 0.6.5 | `MIT` | crates.io | https://github.com/madsmtm/objc2 | normal/build |
| `objc2-app-kit` | 0.2.2 | `MIT` | crates.io | https://github.com/madsmtm/objc2 | normal/build |
| `objc2-app-kit` | 0.3.2 | `Zlib OR Apache-2.0 OR MIT` | crates.io | https://github.com/madsmtm/objc2 | normal/build |
| `objc2-audio-toolbox` | 0.3.2 | `Zlib OR Apache-2.0 OR MIT` | crates.io | https://github.com/madsmtm/objc2 | normal/build |
| `objc2-avf-audio` | 0.3.2 | `Zlib OR Apache-2.0 OR MIT` | crates.io | https://github.com/madsmtm/objc2 | normal/build |
| `objc2-cloud-kit` | 0.2.2 | `MIT` | crates.io | https://github.com/madsmtm/objc2 | normal/build |
| `objc2-contacts` | 0.2.2 | `MIT` | crates.io | https://github.com/madsmtm/objc2 | normal/build |
| `objc2-core-audio` | 0.3.2 | `Zlib OR Apache-2.0 OR MIT` | crates.io | https://github.com/madsmtm/objc2 | normal/build |
| `objc2-core-audio-types` | 0.3.2 | `Zlib OR Apache-2.0 OR MIT` | crates.io | https://github.com/madsmtm/objc2 | normal/build |
| `objc2-core-data` | 0.2.2 | `MIT` | crates.io | https://github.com/madsmtm/objc2 | normal/build |
| `objc2-core-foundation` | 0.3.2 | `Zlib OR Apache-2.0 OR MIT` | crates.io | https://github.com/madsmtm/objc2 | normal/build |
| `objc2-core-graphics` | 0.3.2 | `Zlib OR Apache-2.0 OR MIT` | crates.io | https://github.com/madsmtm/objc2 | normal/build |
| `objc2-core-image` | 0.2.2 | `MIT` | crates.io | https://github.com/madsmtm/objc2 | normal/build |
| `objc2-core-location` | 0.2.2 | `MIT` | crates.io | https://github.com/madsmtm/objc2 | normal/build |
| `objc2-encode` | 4.1.0 | `MIT` | crates.io | https://github.com/madsmtm/objc2 | normal/build |
| `objc2-foundation` | 0.2.2 | `MIT` | crates.io | https://github.com/madsmtm/objc2 | normal/build |
| `objc2-foundation` | 0.3.2 | `MIT` | crates.io | https://github.com/madsmtm/objc2 | normal/build |
| `objc2-io-surface` | 0.3.2 | `Zlib OR Apache-2.0 OR MIT` | crates.io | https://github.com/madsmtm/objc2 | normal/build |
| `objc2-link-presentation` | 0.2.2 | `MIT` | crates.io | https://github.com/madsmtm/objc2 | normal/build |
| `objc2-metal` | 0.2.2 | `MIT` | crates.io | https://github.com/madsmtm/objc2 | normal/build |
| `objc2-metal` | 0.3.2 | `Zlib OR Apache-2.0 OR MIT` | crates.io | https://github.com/madsmtm/objc2 | normal/build |
| `objc2-quartz-core` | 0.2.2 | `MIT` | crates.io | https://github.com/madsmtm/objc2 | normal/build |
| `objc2-quartz-core` | 0.3.2 | `Zlib OR Apache-2.0 OR MIT` | crates.io | https://github.com/madsmtm/objc2 | normal/build |
| `objc2-symbols` | 0.2.2 | `MIT` | crates.io | https://github.com/madsmtm/objc2 | normal/build |
| `objc2-ui-kit` | 0.2.2 | `MIT` | crates.io | https://github.com/madsmtm/objc2 | normal/build |
| `objc2-ui-kit` | 0.3.2 | `Zlib OR Apache-2.0 OR MIT` | crates.io | https://github.com/madsmtm/objc2 | normal/build |
| `objc2-uniform-type-identifiers` | 0.2.2 | `MIT` | crates.io | https://github.com/madsmtm/objc2 | normal/build |
| `objc2-uniform-type-identifiers` | 0.3.2 | `Zlib OR Apache-2.0 OR MIT` | crates.io | https://github.com/madsmtm/objc2 | normal/build |
| `objc2-user-notifications` | 0.2.2 | `MIT` | crates.io | https://github.com/madsmtm/objc2 | normal/build |
| `objc_exception` | 0.1.2 | `MIT` | crates.io | http://github.com/SSheldon/rust-objc-exception | normal/build |
| `objc_id` | 0.1.1 | `MIT` | crates.io | http://github.com/SSheldon/rust-objc-id | normal/build |
| `object` | 0.39.1 | `Apache-2.0 OR MIT` | crates.io | https://github.com/gimli-rs/object | normal/build |
| `once_cell` | 1.21.4 | `MIT OR Apache-2.0` | crates.io | https://github.com/matklad/once_cell | normal/build |
| `oo7` | 0.5.0 | `MIT` | crates.io | https://github.com/bilelmoussaoui/oo7 | normal/build |
| `open` | 5.4.5 | `MIT` | crates.io | https://github.com/Byron/open-rs | normal/build |
| `openssl-probe` | 0.2.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/rustls/openssl-probe | normal/build |
| `option-ext` | 0.2.0 | `MPL-2.0` | crates.io | https://github.com/soc/option-ext.git | normal/build |
| `orbclient` | 0.3.55 | `MIT` | crates.io | https://gitlab.redox-os.org/redox-os/orbclient | normal/build |
| `ordered-float` | 5.5.1 | `MIT` | crates.io | https://github.com/reem/rust-ordered-float | normal/build |
| `ordered-stream` | 0.2.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/danieldg/ordered-stream | normal/build |
| `os_pipe` | 1.2.3 | `MIT` | crates.io | https://github.com/oconnor663/os_pipe.rs | normal/build |
| `owned_ttf_parser` | 0.25.1 | `Apache-2.0` | crates.io | https://github.com/alexheretic/owned-ttf-parser | normal/build |
| `parking` | 2.2.1 | `Apache-2.0 OR MIT` | crates.io | https://github.com/smol-rs/parking | normal/build |
| `parking_lot` | 0.12.5 | `MIT OR Apache-2.0` | crates.io | https://github.com/Amanieu/parking_lot | normal/build |
| `parking_lot_core` | 0.9.12 | `MIT OR Apache-2.0` | crates.io | https://github.com/Amanieu/parking_lot | normal/build |
| `paste` | 1.0.15 | `MIT OR Apache-2.0` | crates.io | https://github.com/dtolnay/paste | normal/build |
| `pastey` | 0.1.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/as1100k/pastey | normal/build |
| `pathfinder_geometry` | 0.5.1 | `MIT/Apache-2.0` | crates.io | https://github.com/servo/pathfinder | normal/build |
| `pathfinder_simd` | 0.5.7 | `MIT OR Apache-2.0` | crates.io | https://github.com/servo/pathfinder | normal/build |
| `pbkdf2` | 0.12.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/RustCrypto/password-hashes/tree/master/pbkdf2 | normal/build |
| `peniko` | 0.6.1 | `Apache-2.0 OR MIT` | crates.io | https://github.com/linebender/peniko | normal/build |
| `percent-encoding` | 2.3.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/servo/rust-url/ | normal/build |
| `petgraph` | 0.8.3 | `MIT OR Apache-2.0` | crates.io | https://github.com/petgraph/petgraph | normal/build |
| `pico-args` | 0.5.0 | `MIT` | crates.io | https://github.com/RazrFalcon/pico-args | normal/build |
| `pin-project` | 1.2.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/taiki-e/pin-project | normal/build |
| `pin-project-internal` | 1.2.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/taiki-e/pin-project | normal/build |
| `pin-project-lite` | 0.2.19 | `Apache-2.0 OR MIT` | crates.io | https://github.com/taiki-e/pin-project-lite | normal/build |
| `pin-utils` | 0.1.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-lang/pin-utils | normal/build |
| `piper` | 0.2.5 | `MIT OR Apache-2.0` | crates.io | https://github.com/smol-rs/piper | normal/build |
| `pkg-config` | 0.3.34 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-lang/pkg-config-rs | normal/build |
| `plain` | 0.2.3 | `MIT/Apache-2.0` | crates.io | https://github.com/randomites/plain | normal/build |
| `png` | 0.17.16 | `MIT OR Apache-2.0` | crates.io | https://github.com/image-rs/image-png | normal/build |
| `png` | 0.18.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/image-rs/image-png | normal/build |
| `polling` | 3.11.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/smol-rs/polling | normal/build |
| `pollster` | 0.2.5 | `Apache-2.0/MIT` | crates.io | https://github.com/zesterer/pollster | normal/build |
| `pollster` | 1.0.3 | `MIT OR Apache-2.0` | crates.io | https://github.com/zesterer/pollster | normal/build |
| `polycool` | 0.4.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/linebender/kurbo | normal/build |
| `portable-atomic` | 1.15.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/taiki-e/portable-atomic | normal/build |
| `portable-atomic-util` | 0.2.8 | `Apache-2.0 OR MIT` | crates.io | https://github.com/taiki-e/portable-atomic-util | normal/build |
| `postage` | 0.5.0 | `MIT` | crates.io | https://github.com/austinjones/postage-rs | normal/build |
| `potential_utf` | 0.1.6 | `Unicode-3.0` | crates.io | https://github.com/unicode-org/icu4x | normal/build |
| `ppv-lite86` | 0.2.21 | `MIT OR Apache-2.0` | crates.io | https://github.com/cryptocorrosion/cryptocorrosion | normal/build |
| `presser` | 0.3.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/EmbarkStudios/presser | normal/build |
| `prettyplease` | 0.2.37 | `MIT OR Apache-2.0` | crates.io | https://github.com/dtolnay/prettyplease | normal/build |
| `primal-check` | 0.3.4 | `MIT OR Apache-2.0` | crates.io | https://github.com/huonw/primal | normal/build |
| `proc-macro-crate` | 3.5.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/bkchr/proc-macro-crate | normal/build |
| `proc-macro2` | 1.0.107 | `MIT OR Apache-2.0` | crates.io | https://github.com/dtolnay/proc-macro2 | normal/build |
| `profiling` | 1.0.18 | `MIT OR Apache-2.0` | crates.io | https://github.com/aclysma/profiling | normal/build |
| `profiling-procmacros` | 1.0.18 | `MIT OR Apache-2.0` | crates.io | https://github.com/aclysma/profiling | normal/build |
| `psm` | 0.1.32 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-lang/stacker/ | normal/build |
| `pxfm` | 0.1.30 | `BSD-3-Clause OR Apache-2.0` | crates.io | https://github.com/awxkee/pxfm | normal/build |
| `qoi` | 0.4.1 | `MIT/Apache-2.0` | crates.io | https://github.com/aldanor/qoi-rust | normal/build |
| `quick-error` | 2.0.1 | `MIT/Apache-2.0` | crates.io | http://github.com/tailhook/quick-error | normal/build |
| `quick-xml` | 0.41.0 | `MIT` | crates.io | https://github.com/tafia/quick-xml | normal/build |
| `quinn` | 0.11.12 | `MIT OR Apache-2.0` | crates.io | https://github.com/quinn-rs/quinn | normal/build |
| `quinn-proto` | 0.11.19 | `MIT OR Apache-2.0` | crates.io | https://github.com/quinn-rs/quinn | normal/build |
| `quinn-udp` | 0.5.16 | `MIT OR Apache-2.0` | crates.io | https://github.com/quinn-rs/quinn | normal/build |
| `quote` | 1.0.47 | `MIT OR Apache-2.0` | crates.io | https://github.com/dtolnay/quote | normal/build |
| `r-efi` | 5.3.0 | `MIT OR Apache-2.0 OR LGPL-2.1-or-later` | crates.io | https://github.com/r-efi/r-efi | normal/build |
| `r-efi` | 6.0.0 | `MIT OR Apache-2.0 OR LGPL-2.1-or-later` | crates.io | https://github.com/r-efi/r-efi | normal/build |
| `rand` | 0.10.4 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-random/rand | normal/build |
| `rand` | 0.8.8 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-random/rand | normal/build |
| `rand` | 0.9.5 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-random/rand | normal/build |
| `rand_chacha` | 0.3.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-random/rand | normal/build |
| `rand_chacha` | 0.9.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-random/rand | normal/build |
| `rand_core` | 0.10.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-random/rand_core | normal/build |
| `rand_core` | 0.6.4 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-random/rand | normal/build |
| `rand_core` | 0.9.5 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-random/rand | normal/build |
| `rand_distr` | 0.6.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-random/rand_distr | normal/build |
| `rand_pcg` | 0.10.3 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-random/rngs | normal/build |
| `range-alloc` | 0.1.5 | `MIT OR Apache-2.0` | crates.io | https://github.com/gfx-rs/range-alloc | normal/build |
| `rangemap` | 1.9.0 | `MIT/Apache-2.0` | crates.io | https://github.com/jeffparsons/rangemap | normal/build |
| `rav1e` | 0.8.1 | `BSD-2-Clause` | crates.io | https://github.com/xiph/rav1e/ | normal/build |
| `ravif` | 0.13.0 | `BSD-3-Clause` | crates.io | https://github.com/kornelski/cavif-rs | normal/build |
| `raw-window-handle` | 0.6.2 | `MIT OR Apache-2.0 OR Zlib` | crates.io | https://github.com/rust-windowing/raw-window-handle | normal/build |
| `raw-window-metal` | 0.4.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/norse-rs/raw-window-metal | normal/build |
| `raw-window-metal` | 1.1.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-windowing/raw-window-metal | normal/build |
| `rayon` | 1.12.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/rayon-rs/rayon | normal/build |
| `rayon-core` | 1.13.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/rayon-rs/rayon | normal/build |
| `read-fonts` | 0.37.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/googlefonts/fontations | normal/build |
| `read-fonts` | 0.41.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/googlefonts/fontations | normal/build |
| `read-fonts` | 0.46.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/googlefonts/fontations | normal/build |
| `realfft` | 3.5.1 | `MIT` | crates.io | https://github.com/HEnquist/realfft | normal/build |
| `redox_syscall` | 0.2.16 | `MIT` | crates.io | https://gitlab.redox-os.org/redox-os/syscall | normal/build |
| `redox_syscall` | 0.4.1 | `MIT` | crates.io | https://gitlab.redox-os.org/redox-os/syscall | normal/build |
| `redox_syscall` | 0.5.18 | `MIT` | crates.io | https://gitlab.redox-os.org/redox-os/syscall | normal/build |
| `redox_syscall` | 0.9.5 | `MIT` | crates.io | https://gitlab.redox-os.org/redox-os/kernel | normal/build |
| `redox_users` | 0.4.6 | `MIT` | crates.io | https://gitlab.redox-os.org/redox-os/users | normal/build |
| `ref-cast` | 1.0.27 | `MIT OR Apache-2.0` | crates.io | https://github.com/dtolnay/ref-cast | normal/build |
| `ref-cast-impl` | 1.0.27 | `MIT OR Apache-2.0` | crates.io | https://github.com/dtolnay/ref-cast | normal/build |
| `regex` | 1.13.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-lang/regex | normal/build |
| `regex-automata` | 0.4.19 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-lang/regex | normal/build |
| `regex-lite` | 0.1.9 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-lang/regex | normal/build |
| `regex-syntax` | 0.8.12 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-lang/regex | normal/build |
| `renderdoc-sys` | 1.1.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/ebkalderon/renderdoc-rs | normal/build |
| `resvg` | 0.45.1 | `Apache-2.0 OR MIT` | crates.io | https://github.com/linebender/resvg | normal/build |
| `rfd` | 0.18.0 | `MIT` | crates.io | https://github.com/PolyMeilex/rfd | normal/build |
| `rgb` | 0.8.53 | `MIT` | crates.io | https://github.com/kornelski/rust-rgb | normal/build |
| `ring` | 0.17.14 | `Apache-2.0 AND ISC` | crates.io | https://github.com/briansmith/ring | normal/build |
| `rodio` | 0.23.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/RustAudio/rodio | normal/build |
| `roxmltree` | 0.20.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/RazrFalcon/roxmltree | normal/build |
| `rsqlite-vfs` | 0.2.0 | `MIT` | crates.io | https://github.com/Spxg/sqlite-wasm-rs | normal/build |
| `rtrb` | 0.3.6 | `MIT OR Apache-2.0` | crates.io | https://github.com/mgeier/rtrb | normal/build |
| `rubato` | 5.1.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/HEnquist/rubato | normal/build |
| `rusqlite` | 0.43.0 | `MIT` | crates.io | https://github.com/rusqlite/rusqlite | normal/build |
| `rust-embed` | 8.14.0 | `MIT` | crates.io | https://pyrossh.dev/repos/rust-embed | normal/build |
| `rust-embed-impl` | 8.14.0 | `MIT` | crates.io | https://pyrossh.dev/repos/rust-embed | normal/build |
| `rust-embed-utils` | 8.14.0 | `MIT` | crates.io | https://pyrossh.dev/repos/rust-embed | normal/build |
| `rustc-hash` | 1.1.0 | `Apache-2.0/MIT` | crates.io | https://github.com/rust-lang-nursery/rustc-hash | normal/build |
| `rustc-hash` | 2.1.3 | `Apache-2.0 OR MIT` | crates.io | https://github.com/rust-lang/rustc-hash | normal/build |
| `rustc_version` | 0.4.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/djc/rustc-version-rs | normal/build |
| `rustfft` | 6.4.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/ejmahler/RustFFT | normal/build |
| `rustix` | 0.38.44 | `Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT` | crates.io | https://github.com/bytecodealliance/rustix | normal/build |
| `rustix` | 1.1.6 | `Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT` | crates.io | https://github.com/bytecodealliance/rustix | normal/build |
| `rustls` | 0.23.47 | `Apache-2.0 OR ISC OR MIT` | crates.io | https://github.com/rustls/rustls | normal/build |
| `rustls-native-certs` | 0.8.5 | `Apache-2.0 OR ISC OR MIT` | crates.io | https://github.com/rustls/rustls-native-certs | normal/build |
| `rustls-pemfile` | 2.2.0 | `Apache-2.0 OR ISC OR MIT` | crates.io | https://github.com/rustls/pemfile | normal/build |
| `rustls-pki-types` | 1.16.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/rustls/pki-types | normal/build |
| `rustls-webpki` | 0.103.17 | `ISC` | crates.io | https://github.com/rustls/webpki | normal/build |
| `rustversion` | 1.0.23 | `MIT OR Apache-2.0` | crates.io | https://github.com/dtolnay/rustversion | normal/build |
| `rusty_aac` | 2.3.0 | `Apache-2.0` | crates.io | https://github.com/Remade-With-Rust/remade_ffmpeg_rs | normal/build |
| `rusty_alloc` | 2.6.0 | `MIT` | crates.io | https://github.com/remade-with-rust/rusty_alloc | normal/build |
| `rusty_alloc-api` | 2.6.0 | `MIT` | crates.io | https://github.com/remade-with-rust/rusty_alloc | normal/build |
| `rusty_h264-accel` | 0.17.4 | `BSD-2-Clause` | crates.io | https://github.com/remade-with-rust/rusty_h264 | normal/build |
| `rusty_h264-common` | 0.17.4 | `BSD-2-Clause` | crates.io | https://github.com/remade-with-rust/rusty_h264 | normal/build |
| `rusty_h264-decoder` | 0.17.4 | `BSD-2-Clause` | crates.io | https://github.com/remade-with-rust/rusty_h264 | normal/build |
| `rusty_h265` | 0.8.0 | `Apache-2.0` | crates.io | https://github.com/Remade-With-Rust/rusty_h265 | normal/build |
| `rusty_h265-accel` | 0.8.0 | `Apache-2.0` | crates.io | https://github.com/Remade-With-Rust/rusty_h265 | normal/build |
| `rustybuzz` | 0.14.1 | `MIT` | crates.io | https://github.com/RazrFalcon/rustybuzz | normal/build |
| `rustybuzz` | 0.20.1 | `MIT` | crates.io | https://github.com/harfbuzz/rustybuzz | normal/build |
| `ryu` | 1.0.23 | `Apache-2.0 OR BSL-1.0` | crates.io | https://github.com/dtolnay/ryu | normal/build |
| `safe_arch` | 0.7.4 | `Zlib OR Apache-2.0 OR MIT` | crates.io | https://github.com/Lokathor/safe_arch | normal/build |
| `same-file` | 1.0.6 | `Unlicense/MIT` | crates.io | https://github.com/BurntSushi/same-file | normal/build |
| `schannel` | 0.1.30 | `MIT` | crates.io | https://github.com/steffengy/schannel-rs | normal/build |
| `schemars` | 1.2.3 | `MIT` | crates.io | https://github.com/GREsau/schemars | normal/build |
| `schemars_derive` | 1.2.3 | `MIT` | crates.io | https://github.com/GREsau/schemars | normal/build |
| `scoped-tls` | 1.0.1 | `MIT/Apache-2.0` | crates.io | https://github.com/alexcrichton/scoped-tls | normal/build |
| `scopeguard` | 1.2.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/bluss/scopeguard | normal/build |
| `screencapturekit` | 0.2.8 | `MIT OR Apache-2.0` | crates.io | https://github.com/svtlabs/screencapturekit-rs/tree/main/screencapturekit | normal/build |
| `screencapturekit-sys` | 0.2.8 | `MIT OR Apache-2.0` | crates.io | https://github.com/svtlabs/screencapturekit-rs/tree/main/screencapturekit-sys | normal/build |
| `sctk-adwaita` | 0.10.1 | `MIT` | crates.io | https://github.com/PolyMeilex/sctk-adwaita | normal/build |
| `seahash` | 4.1.0 | `MIT` | crates.io | https://gitlab.redox-os.org/redox-os/seahash | normal/build |
| `secret-service` | 5.2.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/hwchen/secret-service-rs.git | normal/build |
| `security-framework` | 3.7.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/kornelski/rust-security-framework | normal/build |
| `security-framework-sys` | 2.17.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/kornelski/rust-security-framework | normal/build |
| `self_cell` | 1.3.0 | `Apache-2.0 OR GPL-2.0-only` | crates.io | https://github.com/Voultapher/self_cell | normal/build |
| `semver` | 1.0.28 | `MIT OR Apache-2.0` | crates.io | https://github.com/dtolnay/semver | normal/build |
| `serde` | 1.0.229 | `MIT OR Apache-2.0` | crates.io | https://github.com/serde-rs/serde | normal/build |
| `serde_core` | 1.0.229 | `MIT OR Apache-2.0` | crates.io | https://github.com/serde-rs/serde | normal/build |
| `serde_derive` | 1.0.229 | `MIT OR Apache-2.0` | crates.io | https://github.com/serde-rs/serde | normal/build |
| `serde_derive_internals` | 0.30.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/serde-rs/serde | normal/build |
| `serde_fmt` | 1.1.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/KodrAus/serde_fmt.git | normal/build |
| `serde_json` | 1.0.154 | `MIT OR Apache-2.0` | crates.io | https://github.com/serde-rs/json | normal/build |
| `serde_json_lenient` | 0.2.4 | `MIT/Apache-2.0` | crates.io | https://github.com/google/serde_json_lenient | normal/build |
| `serde_repr` | 0.1.21 | `MIT OR Apache-2.0` | crates.io | https://github.com/dtolnay/serde-repr | normal/build |
| `serde_spanned` | 0.6.9 | `MIT OR Apache-2.0` | crates.io | https://github.com/toml-rs/toml | normal/build |
| `serde_spanned` | 1.1.3 | `MIT OR Apache-2.0` | crates.io | https://github.com/toml-rs/toml | normal/build |
| `serde_urlencoded` | 0.7.1 | `MIT/Apache-2.0` | crates.io | https://github.com/nox/serde_urlencoded | normal/build |
| `sha1_smol` | 1.0.1 | `BSD-3-Clause` | crates.io | https://github.com/mitsuhiko/sha1-smol | normal/build |
| `sha2` | 0.10.9 | `MIT OR Apache-2.0` | crates.io | https://github.com/RustCrypto/hashes | normal/build |
| `sha2` | 0.11.3 | `MIT OR Apache-2.0` | crates.io | https://github.com/RustCrypto/hashes | normal/build |
| `shlex` | 1.3.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/comex/rust-shlex | normal/build |
| `shlex` | 2.0.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/comex/rust-shlex | normal/build |
| `signal-hook-registry` | 1.4.8 | `MIT OR Apache-2.0` | crates.io | https://github.com/vorner/signal-hook | normal/build |
| `simd-adler32` | 0.3.10 | `MIT` | crates.io | https://github.com/mcountryman/simd-adler32 | normal/build |
| `simd_cesu8` | 1.2.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/seancroach/simd_cesu8 | normal/build |
| `simd_helpers` | 0.1.1 | `MIT` | crates.io | https://github.com/lu-zero/simd_helpers | normal/build |
| `simdutf8` | 0.1.5 | `MIT OR Apache-2.0` | crates.io | https://github.com/rusticstuff/simdutf8 | normal/build |
| `simplecss` | 0.2.2 | `Apache-2.0 OR MIT` | crates.io | https://github.com/linebender/simplecss | normal/build |
| `siphasher` | 1.0.4 | `MIT OR Apache-2.0` | crates.io | https://github.com/jedisct1/rust-siphash | normal/build |
| `skrifa` | 0.40.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/googlefonts/fontations | normal/build |
| `skrifa` | 0.44.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/googlefonts/fontations | normal/build |
| `skrifa` | 0.49.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/googlefonts/fontations | normal/build |
| `slab` | 0.4.12 | `MIT` | crates.io | https://github.com/tokio-rs/slab | normal/build |
| `slotmap` | 1.1.1 | `Zlib` | crates.io | https://github.com/orlp/slotmap | normal/build |
| `smallvec` | 1.16.6 | `MIT OR Apache-2.0` | crates.io | https://github.com/smallvec/smallvec | normal/build |
| `smithay-client-toolkit` | 0.19.2 | `MIT` | crates.io | https://github.com/smithay/client-toolkit | normal/build |
| `smithay-client-toolkit` | 0.20.0 | `MIT` | crates.io | https://github.com/smithay/client-toolkit | normal/build |
| `smithay-clipboard` | 0.7.3 | `MIT` | crates.io | https://github.com/smithay/smithay-clipboard | normal/build |
| `smol` | 2.0.2 | `Apache-2.0 OR MIT` | crates.io | https://github.com/smol-rs/smol | normal/build |
| `smol_str` | 0.2.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-analyzer/smol_str | normal/build |
| `smol_str` | 0.3.7 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-lang/rust-analyzer/tree/master/lib/smol_str | normal/build |
| `socket2` | 0.6.5 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-lang/socket2 | normal/build |
| `spin` | 0.9.9 | `MIT` | crates.io | https://github.com/mvdnes/spin-rs.git | normal/build |
| `spirv` | 0.3.0+sdk-1.3.268.0 | `Apache-2.0` | crates.io | https://github.com/gfx-rs/rspirv | normal/build |
| `spirv` | 0.4.0+sdk-1.4.341.0 | `Apache-2.0` | crates.io | https://github.com/gfx-rs/rspirv | normal/build |
| `sqlite-wasm-rs` | 0.6.3 | `MIT` | crates.io | https://github.com/Spxg/sqlite-wasm-rs | normal/build |
| `stable_deref_trait` | 1.2.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/storyyeller/stable_deref_trait | normal/build |
| `stacker` | 0.1.25 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-lang/stacker | normal/build |
| `stacksafe` | 0.1.4 | `Apache-2.0` | crates.io | https://github.com/fast/stacksafe | normal/build |
| `stacksafe-macro` | 0.1.4 | `Apache-2.0` | path/workspace | https://github.com/fast/stacksafe | normal/build |
| `static_assertions` | 1.1.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/nvzqz/static-assertions-rs | normal/build |
| `strength_reduce` | 0.2.4 | `MIT OR Apache-2.0` | crates.io | http://github.com/ejmahler/strength_reduce | normal/build |
| `strict-num` | 0.1.1 | `MIT` | crates.io | https://github.com/RazrFalcon/strict-num | normal/build |
| `strum` | 0.26.3 | `MIT` | crates.io | https://github.com/Peternator7/strum | normal/build |
| `strum` | 0.27.2 | `MIT` | crates.io | https://github.com/Peternator7/strum | normal/build |
| `strum_macros` | 0.26.4 | `MIT` | crates.io | https://github.com/Peternator7/strum | normal/build |
| `strum_macros` | 0.27.2 | `MIT` | crates.io | https://github.com/Peternator7/strum | normal/build |
| `subtle` | 2.6.1 | `BSD-3-Clause` | crates.io | https://github.com/dalek-cryptography/subtle | normal/build |
| `sval` | 2.22.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/sval-rs/sval | normal/build |
| `sval_buffer` | 2.22.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/sval-rs/sval | normal/build |
| `sval_dynamic` | 2.22.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/sval-rs/sval | normal/build |
| `sval_fmt` | 2.22.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/sval-rs/sval | normal/build |
| `sval_json` | 2.22.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/sval-rs/sval | normal/build |
| `sval_nested` | 2.22.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/sval-rs/sval | normal/build |
| `sval_ref` | 2.22.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/sval-rs/sval | normal/build |
| `sval_serde` | 2.22.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/sval-rs/sval | normal/build |
| `svg_fmt` | 0.4.5 | `MIT/Apache-2.0` | crates.io | https://github.com/nical/rust_debug | normal/build |
| `svgtypes` | 0.15.3 | `Apache-2.0 OR MIT` | crates.io | https://github.com/linebender/svgtypes | normal/build |
| `swash` | 0.2.10 | `Apache-2.0 OR MIT` | crates.io | https://github.com/dfrg/swash | normal/build |
| `symphonia` | 0.5.5 | `MPL-2.0` | crates.io | https://github.com/pdeljanov/Symphonia | normal/build |
| `symphonia` | 0.6.1 | `MPL-2.0` | crates.io | https://github.com/pdeljanov/Symphonia | normal/build |
| `symphonia-bundle-flac` | 0.5.5 | `MPL-2.0` | crates.io | https://github.com/pdeljanov/Symphonia | normal/build |
| `symphonia-bundle-flac` | 0.6.1 | `MPL-2.0` | crates.io | https://github.com/pdeljanov/Symphonia | normal/build |
| `symphonia-bundle-mp3` | 0.5.5 | `MPL-2.0` | crates.io | https://github.com/pdeljanov/Symphonia | normal/build |
| `symphonia-bundle-mp3` | 0.6.1 | `MPL-2.0` | crates.io | https://github.com/pdeljanov/Symphonia | normal/build |
| `symphonia-codec-aac` | 0.5.5 | `MPL-2.0` | crates.io | https://github.com/pdeljanov/Symphonia | normal/build |
| `symphonia-codec-aac` | 0.6.1 | `MPL-2.0` | crates.io | https://github.com/pdeljanov/Symphonia | normal/build |
| `symphonia-codec-adpcm` | 0.6.1 | `MPL-2.0` | crates.io | https://github.com/pdeljanov/Symphonia | normal/build |
| `symphonia-codec-alac` | 0.6.1 | `MPL-2.0` | crates.io | https://github.com/pdeljanov/Symphonia | normal/build |
| `symphonia-codec-pcm` | 0.5.5 | `MPL-2.0` | crates.io | https://github.com/pdeljanov/Symphonia | normal/build |
| `symphonia-codec-pcm` | 0.6.1 | `MPL-2.0` | crates.io | https://github.com/pdeljanov/Symphonia | normal/build |
| `symphonia-codec-vorbis` | 0.5.5 | `MPL-2.0` | crates.io | https://github.com/pdeljanov/Symphonia | normal/build |
| `symphonia-codec-vorbis` | 0.6.1 | `MPL-2.0` | crates.io | https://github.com/pdeljanov/Symphonia | normal/build |
| `symphonia-common` | 0.6.1 | `MPL-2.0` | crates.io | https://github.com/pdeljanov/Symphonia | normal/build |
| `symphonia-core` | 0.5.5 | `MPL-2.0` | crates.io | https://github.com/pdeljanov/Symphonia | normal/build |
| `symphonia-core` | 0.6.1 | `MPL-2.0` | crates.io | https://github.com/pdeljanov/Symphonia | normal/build |
| `symphonia-format-caf` | 0.6.1 | `MPL-2.0` | crates.io | https://github.com/pdeljanov/Symphonia | normal/build |
| `symphonia-format-isomp4` | 0.5.5 | `MPL-2.0` | crates.io | https://github.com/pdeljanov/Symphonia | normal/build |
| `symphonia-format-isomp4` | 0.6.1 | `MPL-2.0` | crates.io | https://github.com/pdeljanov/Symphonia | normal/build |
| `symphonia-format-mkv` | 0.6.1 | `MPL-2.0` | crates.io | https://github.com/pdeljanov/Symphonia | normal/build |
| `symphonia-format-ogg` | 0.5.5 | `MPL-2.0` | crates.io | https://github.com/pdeljanov/Symphonia | normal/build |
| `symphonia-format-ogg` | 0.6.1 | `MPL-2.0` | crates.io | https://github.com/pdeljanov/Symphonia | normal/build |
| `symphonia-format-riff` | 0.5.5 | `MPL-2.0` | crates.io | https://github.com/pdeljanov/Symphonia | normal/build |
| `symphonia-format-riff` | 0.6.1 | `MPL-2.0` | crates.io | https://github.com/pdeljanov/Symphonia | normal/build |
| `symphonia-metadata` | 0.5.5 | `MPL-2.0` | crates.io | https://github.com/pdeljanov/Symphonia | normal/build |
| `symphonia-metadata` | 0.6.1 | `MPL-2.0` | crates.io | https://github.com/pdeljanov/Symphonia | normal/build |
| `symphonia-utils-xiph` | 0.5.5 | `MPL-2.0` | crates.io | https://github.com/pdeljanov/Symphonia | normal/build |
| `syn` | 1.0.109 | `MIT OR Apache-2.0` | crates.io | https://github.com/dtolnay/syn | normal/build |
| `syn` | 2.0.119 | `MIT OR Apache-2.0` | crates.io | https://github.com/dtolnay/syn | normal/build |
| `syn` | 3.0.10 | `MIT OR Apache-2.0` | crates.io | https://github.com/dtolnay/syn | normal/build |
| `sync_wrapper` | 1.0.2 | `Apache-2.0` | crates.io | https://github.com/Actyx/sync_wrapper | normal/build |
| `synstructure` | 0.14.0 | `MIT` | crates.io | https://github.com/mystor/synstructure | normal/build |
| `sys-locale` | 0.3.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/1Password/sys-locale | normal/build |
| `sysinfo` | 0.31.4 | `MIT` | crates.io | https://github.com/GuillaumeGomez/sysinfo | normal/build |
| `system-configuration` | 0.6.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/mullvad/system-configuration-rs | normal/build |
| `system-configuration-sys` | 0.6.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/mullvad/system-configuration-rs | normal/build |
| `taffy` | 0.9.0 | `MIT` | crates.io | https://github.com/DioxusLabs/taffy | normal/build |
| `take-until` | 0.2.0 | `MIT` | crates.io | https://github.com/hdevalke/take-until.git | normal/build |
| `tao-core-video-sys` | 0.2.0 | `MIT` | crates.io |  | normal/build |
| `tar` | 0.4.46 | `MIT OR Apache-2.0` | crates.io | https://github.com/composefs/tar-rs | normal/build |
| `target-features` | 0.1.6 | `MIT OR Apache-2.0` | crates.io | https://github.com/calebzulawski/target-features | normal/build |
| `tempfile` | 3.27.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/Stebalien/tempfile | normal/build |
| `tendril` | 0.4.3 | `MIT/Apache-2.0` | crates.io | https://github.com/servo/tendril | normal/build |
| `termcolor` | 1.4.1 | `Unlicense OR MIT` | crates.io | https://github.com/BurntSushi/termcolor | normal/build |
| `thiserror` | 1.0.69 | `MIT OR Apache-2.0` | crates.io | https://github.com/dtolnay/thiserror | normal/build |
| `thiserror` | 2.0.21 | `MIT OR Apache-2.0` | crates.io | https://github.com/dtolnay/thiserror | normal/build |
| `thiserror-impl` | 1.0.69 | `MIT OR Apache-2.0` | crates.io | https://github.com/dtolnay/thiserror | normal/build |
| `thiserror-impl` | 2.0.21 | `MIT OR Apache-2.0` | crates.io | https://github.com/dtolnay/thiserror | normal/build |
| `tiff` | 0.11.3 | `MIT` | crates.io | https://github.com/image-rs/image-tiff | normal/build |
| `tiny-keccak` | 2.0.2 | `CC0-1.0` | crates.io | https://github.com/debris/tiny-keccak | normal/build |
| `tiny-skia` | 0.11.4 | `BSD-3-Clause` | crates.io | https://github.com/RazrFalcon/tiny-skia | normal/build |
| `tiny-skia-path` | 0.11.4 | `BSD-3-Clause` | crates.io | https://github.com/RazrFalcon/tiny-skia/tree/master/path | normal/build |
| `tinystr` | 0.8.5 | `Unicode-3.0` | crates.io | https://github.com/unicode-org/icu4x | normal/build |
| `tinyvec` | 1.13.3 | `Zlib OR Apache-2.0 OR MIT` | crates.io | https://github.com/Lokathor/tinyvec | normal/build |
| `tokio` | 1.54.1 | `MIT` | crates.io | https://github.com/tokio-rs/tokio | normal/build |
| `tokio-rustls` | 0.26.6 | `MIT OR Apache-2.0` | crates.io | https://github.com/rustls/tokio-rustls | normal/build |
| `tokio-socks` | 0.5.3 | `MIT` | crates.io | https://github.com/sticnarf/tokio-socks | normal/build |
| `tokio-util` | 0.7.20 | `MIT` | crates.io | https://github.com/tokio-rs/tokio | normal/build |
| `toml` | 0.8.23 | `MIT OR Apache-2.0` | crates.io | https://github.com/toml-rs/toml | normal/build |
| `toml` | 1.2.3+spec-1.1.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/toml-rs/toml | normal/build |
| `toml_datetime` | 0.6.11 | `MIT OR Apache-2.0` | crates.io | https://github.com/toml-rs/toml | normal/build |
| `toml_datetime` | 1.1.3+spec-1.1.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/toml-rs/toml | normal/build |
| `toml_edit` | 0.22.27 | `MIT OR Apache-2.0` | crates.io | https://github.com/toml-rs/toml | normal/build |
| `toml_edit` | 0.25.21+spec-1.1.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/toml-rs/toml | normal/build |
| `toml_parser` | 1.1.7+spec-1.1.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/toml-rs/toml | normal/build |
| `toml_write` | 0.1.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/toml-rs/toml | normal/build |
| `toml_writer` | 1.2.0+spec-1.1.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/toml-rs/toml | normal/build |
| `tower` | 0.5.3 | `MIT` | crates.io | https://github.com/tower-rs/tower | normal/build |
| `tower-layer` | 0.3.3 | `MIT` | crates.io | https://github.com/tower-rs/tower | normal/build |
| `tower-service` | 0.3.3 | `MIT` | crates.io | https://github.com/tower-rs/tower | normal/build |
| `tracing` | 0.1.44 | `MIT` | crates.io | https://github.com/tokio-rs/tracing | normal/build |
| `tracing-attributes` | 0.1.31 | `MIT` | crates.io | https://github.com/tokio-rs/tracing | normal/build |
| `tracing-core` | 0.1.36 | `MIT` | crates.io | https://github.com/tokio-rs/tracing | normal/build |
| `trait-variant` | 0.1.3 | `MIT OR Apache-2.0` | crates.io | https://github.com/rust-lang/impl-trait-utils | normal/build |
| `transpose` | 0.2.3 | `MIT OR Apache-2.0` | crates.io | https://github.com/ejmahler/transpose | normal/build |
| `tree_magic_mini` | 3.2.2 | `MIT` | crates.io | https://github.com/mbrubeck/tree_magic/ | normal/build |
| `try-lock` | 0.2.5 | `MIT` | crates.io | https://github.com/seanmonstar/try-lock | normal/build |
| `ttf-parser` | 0.20.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/RazrFalcon/ttf-parser | normal/build |
| `ttf-parser` | 0.21.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/RazrFalcon/ttf-parser | normal/build |
| `ttf-parser` | 0.25.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/harfbuzz/ttf-parser | normal/build |
| `type-map` | 0.5.1 | `MIT/Apache-2.0` | crates.io | https://github.com/kardeiz/type-map | normal/build |
| `typed-path` | 0.13.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/chipsenkbeil/typed-path | normal/build |
| `typeid` | 1.0.3 | `MIT OR Apache-2.0` | crates.io | https://github.com/dtolnay/typeid | normal/build |
| `typenum` | 1.20.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/paholg/typenum | normal/build |
| `uds_windows` | 1.2.1 | `MIT` | crates.io | https://github.com/haraldh/rust_uds_windows | normal/build |
| `unicase` | 2.10.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/seanmonstar/unicase | normal/build |
| `unicode-bidi` | 0.3.18 | `MIT OR Apache-2.0` | crates.io | https://github.com/servo/unicode-bidi | normal/build |
| `unicode-bidi-mirroring` | 0.2.0 | `MIT/Apache-2.0` | crates.io | https://github.com/RazrFalcon/unicode-bidi-mirroring | normal/build |
| `unicode-bidi-mirroring` | 0.4.0 | `MIT/Apache-2.0` | crates.io | https://github.com/RazrFalcon/unicode-bidi-mirroring | normal/build |
| `unicode-ccc` | 0.2.0 | `MIT/Apache-2.0` | crates.io | https://github.com/RazrFalcon/unicode-ccc | normal/build |
| `unicode-ccc` | 0.4.0 | `MIT/Apache-2.0` | crates.io | https://github.com/RazrFalcon/unicode-ccc | normal/build |
| `unicode-general-category` | 1.1.0 | `Apache-2.0` | crates.io | https://github.com/yeslogic/unicode-general-category | normal/build |
| `unicode-ident` | 1.0.27 | `(MIT OR Apache-2.0) AND Unicode-3.0` | crates.io | https://github.com/dtolnay/unicode-ident | normal/build |
| `unicode-linebreak` | 0.1.5 | `Apache-2.0` | crates.io | https://github.com/axelf4/unicode-linebreak | normal/build |
| `unicode-properties` | 0.1.5 | `(MIT OR Apache-2.0) AND Unicode-3.0` | crates.io | https://github.com/unicode-rs/unicode-properties | normal/build |
| `unicode-script` | 0.5.9 | `MIT OR Apache-2.0` | crates.io | https://github.com/unicode-rs/unicode-script | normal/build |
| `unicode-segmentation` | 1.13.3 | `MIT OR Apache-2.0` | crates.io | https://github.com/unicode-rs/unicode-segmentation | normal/build |
| `unicode-vo` | 0.1.0 | `MIT/Apache-2.0` | crates.io | https://github.com/RazrFalcon/unicode-vo | normal/build |
| `unicode-width` | 0.2.3 | `MIT OR Apache-2.0` | crates.io | https://github.com/unicode-rs/unicode-width | normal/build |
| `untrusted` | 0.9.0 | `ISC` | crates.io | https://github.com/briansmith/untrusted | normal/build |
| `ureq` | 3.5.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/algesten/ureq | normal/build |
| `ureq-proto` | 0.7.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/algesten/ureq-proto | normal/build |
| `url` | 2.5.9 | `MIT OR Apache-2.0` | crates.io | https://github.com/servo/rust-url | normal/build |
| `usvg` | 0.45.1 | `Apache-2.0 OR MIT` | crates.io | https://github.com/linebender/resvg | normal/build |
| `utf-8` | 0.7.6 | `MIT OR Apache-2.0` | crates.io | https://github.com/SimonSapin/rust-utf8 | normal/build |
| `utf8-zero` | 0.8.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/algesten/utf8-zero | normal/build |
| `utf8_iter` | 1.1.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/hsivonen/utf8_iter | normal/build |
| `utf_types` | 1.0.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/hsivonen/utf_types | normal/build |
| `uuid` | 1.29.3 | `Apache-2.0 OR MIT` | crates.io | https://github.com/uuid-rs/uuid | normal/build |
| `v_frame` | 0.3.9 | `BSD-2-Clause` | crates.io | https://github.com/rust-av/v_frame | normal/build |
| `value-bag` | 1.14.1 | `Apache-2.0 OR MIT` | crates.io | https://github.com/sval-rs/value-bag | normal/build |
| `value-bag-serde1` | 1.14.1 | `Apache-2.0 OR MIT` | crates.io |  | normal/build |
| `value-bag-sval2` | 1.14.1 | `Apache-2.0 OR MIT` | crates.io |  | normal/build |
| `vcpkg` | 0.2.15 | `MIT/Apache-2.0` | crates.io | https://github.com/mcgoo/vcpkg-rs | normal/build |
| `vello_common` | 0.4.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/linebender/vello | normal/build |
| `vello_cpu` | 0.4.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/linebender/vello | normal/build |
| `version_check` | 0.9.5 | `MIT/Apache-2.0` | crates.io | https://github.com/SergioBenitez/version_check | normal/build |
| `visibility` | 0.1.1 | `Zlib OR MIT OR Apache-2.0` | crates.io | https://github.com/danielhenrymantilla/visibility.rs | normal/build |
| `vswhom` | 0.1.0 | `MIT` | crates.io | https://github.com/nabijaczleweli/vswhom.rs | normal/build |
| `vswhom-sys` | 0.1.3 | `MIT` | crates.io | https://github.com/nabijaczleweli/vswhom-sys.rs | normal/build |
| `waker-fn` | 1.2.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/smol-rs/waker-fn | normal/build |
| `walkdir` | 2.5.1 | `Unlicense/MIT` | crates.io | https://github.com/BurntSushi/walkdir | normal/build |
| `want` | 0.3.2 | `MIT` | crates.io | https://github.com/seanmonstar/want | normal/build |
| `wasi` | 0.11.1+wasi-snapshot-preview1 | `Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT` | crates.io | https://github.com/bytecodealliance/wasi | normal/build |
| `wasip2` | 1.0.4+wasi-0.2.12 | `Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT` | crates.io | https://github.com/bytecodealliance/wasi-rs | normal/build |
| `wasm-bindgen` | 0.2.130 | `MIT OR Apache-2.0` | crates.io | https://github.com/wasm-bindgen/wasm-bindgen | normal/build |
| `wasm-bindgen-futures` | 0.4.80 | `MIT OR Apache-2.0` | crates.io | https://github.com/wasm-bindgen/wasm-bindgen/tree/master/crates/futures | normal/build |
| `wasm-bindgen-macro` | 0.2.130 | `MIT OR Apache-2.0` | crates.io | https://github.com/wasm-bindgen/wasm-bindgen/tree/master/crates/macro | normal/build |
| `wasm-bindgen-macro-support` | 0.2.130 | `MIT OR Apache-2.0` | crates.io | https://github.com/wasm-bindgen/wasm-bindgen/tree/main/crates/macro-support | normal/build |
| `wasm-bindgen-shared` | 0.2.130 | `MIT OR Apache-2.0` | crates.io | https://github.com/wasm-bindgen/wasm-bindgen/tree/master/crates/shared | normal/build |
| `wasm-streams` | 0.4.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/MattiasBuelens/wasm-streams/ | normal/build |
| `wayland-backend` | 0.3.17 | `MIT` | crates.io | https://github.com/smithay/wayland-rs | normal/build |
| `wayland-client` | 0.31.15 | `MIT` | crates.io | https://github.com/smithay/wayland-rs | normal/build |
| `wayland-csd-frame` | 0.3.0 | `MIT` | crates.io | https://github.com/rust-windowing/wayland-csd-frame | normal/build |
| `wayland-cursor` | 0.31.14 | `MIT` | crates.io | https://github.com/smithay/wayland-rs | normal/build |
| `wayland-protocols` | 0.31.2 | `MIT` | crates.io | https://github.com/smithay/wayland-rs | normal/build |
| `wayland-protocols` | 0.32.13 | `MIT` | crates.io | https://github.com/smithay/wayland-rs | normal/build |
| `wayland-protocols-experimental` | 20250721.0.1 | `MIT` | crates.io | https://github.com/smithay/wayland-rs | normal/build |
| `wayland-protocols-misc` | 0.3.12 | `MIT` | crates.io | https://github.com/smithay/wayland-rs | normal/build |
| `wayland-protocols-plasma` | 0.2.0 | `MIT` | crates.io | https://github.com/smithay/wayland-rs | normal/build |
| `wayland-protocols-plasma` | 0.3.12 | `MIT` | crates.io | https://github.com/smithay/wayland-rs | normal/build |
| `wayland-protocols-wlr` | 0.3.12 | `MIT` | crates.io | https://github.com/smithay/wayland-rs | normal/build |
| `wayland-scanner` | 0.31.11 | `MIT` | crates.io | https://github.com/smithay/wayland-rs | normal/build |
| `wayland-sys` | 0.31.11 | `MIT` | crates.io | https://github.com/smithay/wayland-rs | normal/build |
| `web-sys` | 0.3.107 | `MIT OR Apache-2.0` | crates.io | https://github.com/wasm-bindgen/wasm-bindgen/tree/master/crates/web-sys | normal/build |
| `web-time` | 1.1.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/daxpedda/web-time | normal/build |
| `webbrowser` | 1.2.8 | `MIT OR Apache-2.0` | crates.io | https://github.com/amodm/webbrowser-rs | normal/build |
| `webpki-roots` | 1.0.12 | `CDLA-Permissive-2.0` | crates.io | https://github.com/rustls/webpki-roots | normal/build |
| `weezl` | 0.1.12 | `MIT OR Apache-2.0` | crates.io | https://github.com/image-rs/weezl | normal/build |
| `wgpu` | 30.0.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/gfx-rs/wgpu | normal/build |
| `wgpu-core` | 30.0.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/gfx-rs/wgpu | normal/build |
| `wgpu-core-deps-apple` | 30.0.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/gfx-rs/wgpu | normal/build |
| `wgpu-core-deps-emscripten` | 30.0.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/gfx-rs/wgpu | normal/build |
| `wgpu-core-deps-wasm` | 30.0.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/gfx-rs/wgpu | normal/build |
| `wgpu-core-deps-windows-linux-android` | 30.0.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/gfx-rs/wgpu | normal/build |
| `wgpu-hal` | 30.0.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/gfx-rs/wgpu | normal/build |
| `wgpu-naga-bridge` | 30.0.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/gfx-rs/wgpu | normal/build |
| `wgpu-types` | 30.0.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/gfx-rs/wgpu | normal/build |
| `which` | 6.0.3 | `MIT` | crates.io | https://github.com/harryfei/which-rs.git | normal/build |
| `wide` | 0.7.33 | `Zlib OR Apache-2.0 OR MIT` | crates.io | https://github.com/Lokathor/wide | normal/build |
| `winapi` | 0.3.9 | `MIT/Apache-2.0` | crates.io | https://github.com/retep998/winapi-rs | normal/build |
| `winapi-i686-pc-windows-gnu` | 0.4.0 | `MIT/Apache-2.0` | crates.io | https://github.com/retep998/winapi-rs | normal/build |
| `winapi-util` | 0.1.11 | `Unlicense OR MIT` | crates.io | https://github.com/BurntSushi/winapi-util | normal/build |
| `winapi-x86_64-pc-windows-gnu` | 0.4.0 | `MIT/Apache-2.0` | crates.io | https://github.com/retep998/winapi-rs | normal/build |
| `windowfunctions` | 0.1.1 | `MIT` | crates.io | https://github.com/HEnquist/windowfunctions-rs | normal/build |
| `windows` | 0.57.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows` | 0.61.3 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows` | 0.62.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows-capture` | 1.5.0 | `MIT` | crates.io | https://github.com/NiiightmareXD/windows-capture | normal/build |
| `windows-collections` | 0.2.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows-collections` | 0.3.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows-core` | 0.57.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows-core` | 0.61.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows-core` | 0.62.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows-future` | 0.2.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows-future` | 0.3.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows-implement` | 0.57.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows-implement` | 0.60.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows-interface` | 0.57.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows-interface` | 0.59.3 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows-link` | 0.1.3 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows-link` | 0.2.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows-native-keyring-store` | 1.1.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/open-source-cooperative/windows-native-keyring-store.git | normal/build |
| `windows-numerics` | 0.2.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows-numerics` | 0.3.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows-registry` | 0.4.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows-registry` | 0.5.3 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows-result` | 0.1.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows-result` | 0.3.4 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows-result` | 0.4.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows-strings` | 0.3.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows-strings` | 0.4.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows-strings` | 0.5.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows-sys` | 0.48.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows-sys` | 0.52.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows-sys` | 0.59.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows-sys` | 0.60.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows-sys` | 0.61.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows-targets` | 0.48.5 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows-targets` | 0.52.6 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows-targets` | 0.53.5 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows-threading` | 0.1.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows-threading` | 0.2.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows_aarch64_gnullvm` | 0.48.5 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows_aarch64_gnullvm` | 0.52.6 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows_aarch64_gnullvm` | 0.53.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows_aarch64_msvc` | 0.48.5 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows_aarch64_msvc` | 0.52.6 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows_aarch64_msvc` | 0.53.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows_i686_gnu` | 0.48.5 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows_i686_gnu` | 0.52.6 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows_i686_gnu` | 0.53.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows_i686_gnullvm` | 0.52.6 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows_i686_gnullvm` | 0.53.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows_i686_msvc` | 0.48.5 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows_i686_msvc` | 0.52.6 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows_i686_msvc` | 0.53.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows_x86_64_gnu` | 0.48.5 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows_x86_64_gnu` | 0.52.6 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows_x86_64_gnu` | 0.53.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows_x86_64_gnullvm` | 0.48.5 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows_x86_64_gnullvm` | 0.52.6 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows_x86_64_gnullvm` | 0.53.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows_x86_64_msvc` | 0.48.5 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows_x86_64_msvc` | 0.52.6 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `windows_x86_64_msvc` | 0.53.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/microsoft/windows-rs | normal/build |
| `winit` | 0.30.13 | `Apache-2.0` | crates.io | https://github.com/rust-windowing/winit | normal/build |
| `winnow` | 0.7.15 | `MIT` | crates.io | https://github.com/winnow-rs/winnow | normal/build |
| `winnow` | 1.0.5 | `MIT` | crates.io | https://github.com/winnow-rs/winnow | normal/build |
| `winreg` | 0.56.0 | `MIT` | crates.io | https://github.com/gentoo90/winreg-rs | normal/build |
| `winsafe` | 0.0.19 | `MIT` | crates.io | https://github.com/rodrigocfd/winsafe | normal/build |
| `wio` | 0.2.2 | `MIT/Apache-2.0` | crates.io | https://github.com/retep998/wio-rs | normal/build |
| `wit-bindgen` | 0.57.1 | `Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT` | crates.io | https://github.com/bytecodealliance/wit-bindgen | normal/build |
| `wl-clipboard-rs` | 0.9.5 | `MIT OR Apache-2.0` | crates.io | https://github.com/YaLTeR/wl-clipboard-rs | normal/build |
| `writeable` | 0.6.4 | `Unicode-3.0` | crates.io | https://github.com/unicode-org/icu4x | normal/build |
| `wsola` | 0.3.0 | `MIT` | crates.io | https://github.com/jhheider/pdcst | normal/build |
| `x11` | 2.21.0 | `MIT` | crates.io | https://github.com/AltF02/x11-rs.git | normal/build |
| `x11-clipboard` | 0.9.3 | `MIT` | crates.io | https://github.com/quininer/x11-clipboard | normal/build |
| `x11-dl` | 2.21.0 | `MIT` | crates.io | https://github.com/AltF02/x11-rs.git | normal/build |
| `x11rb` | 0.13.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/psychon/x11rb | normal/build |
| `x11rb-protocol` | 0.13.2 | `MIT OR Apache-2.0` | crates.io | https://github.com/psychon/x11rb | normal/build |
| `xattr` | 0.2.3 | `MIT` | path/workspace |  | normal/build |
| `xattr` | 1.7.0 | `MIT OR Apache-2.0` | crates.io | https://github.com/Stebalien/xattr | normal/build |
| `xcb` | 1.7.1 | `MIT` | crates.io | https://github.com/rust-x-bindings/rust-xcb | normal/build |
| `xcursor` | 0.3.11 | `MIT` | crates.io | https://github.com/esposm03/xcursor-rs | normal/build |
| `xim-ctext` | 0.3.0 | `MIT` | crates.io | https://github.com/Riey/xim-rs | normal/build |
| `xim-parser` | 0.2.2 | `MIT` | crates.io | https://github.com/Riey/xim-rs | normal/build |
| `xkbcommon` | 0.8.0 | `MIT` | crates.io | https://github.com/rust-x-bindings/xkbcommon-rs | normal/build |
| `xkbcommon-dl` | 0.4.2 | `MIT` | crates.io | https://github.com/rust-windowing/xkbcommon-dl | normal/build |
| `xkeysym` | 0.2.1 | `MIT OR Apache-2.0 OR Zlib` | crates.io | https://github.com/notgull/xkeysym | normal/build |
| `xml-rs` | 0.8.29 | `MIT` | crates.io | https://github.com/kornelski/xml-rs | normal/build |
| `xmlwriter` | 0.1.0 | `MIT` | crates.io | https://github.com/RazrFalcon/xmlwriter | normal/build |
| `xz2` | 0.1.7 | `MIT/Apache-2.0` | crates.io | https://github.com/alexcrichton/xz2-rs | normal/build |
| `y4m` | 0.8.0 | `MIT` | crates.io | https://github.com/image-rs/y4m.git | normal/build |
| `yazi` | 0.2.2 | `Apache-2.0 OR MIT` | crates.io | https://github.com/dfrg/yazi | normal/build |
| `yeslogic-fontconfig-sys` | 6.0.2 | `MIT` | crates.io | https://github.com/yeslogic/fontconfig-rs | normal/build |
| `yoke` | 0.8.4 | `Unicode-3.0` | crates.io | https://github.com/unicode-org/icu4x | normal/build |
| `yoke-derive` | 0.8.4 | `Unicode-3.0` | crates.io | https://github.com/unicode-org/icu4x | normal/build |
| `zbus` | 5.19.0 | `MIT` | crates.io | https://github.com/z-galaxy/zbus/ | normal/build |
| `zbus` | 6.6.0 | `MIT` | crates.io | https://github.com/z-galaxy/zbus/ | normal/build |
| `zbus-secret-service-keyring-store` | 1.0.1 | `MIT OR Apache-2.0` | crates.io | https://github.com/open-source-cooperative/zbus-secret-service-keyring-store.git | normal/build |
| `zbus_macros` | 5.19.0 | `MIT` | crates.io | https://github.com/z-galaxy/zbus/ | normal/build |
| `zbus_macros` | 6.6.0 | `MIT` | crates.io | https://github.com/z-galaxy/zbus/ | normal/build |
| `zbus_names` | 4.3.5 | `MIT` | crates.io | https://github.com/z-galaxy/zbus/ | normal/build |
| `zbus_utils` | 6.2.0 | `MIT` | crates.io | https://github.com/z-galaxy/zbus/ | normal/build |
| `zcheapstr` | 1.4.0 | `MIT` | crates.io | https://github.com/z-galaxy/zcheapstr/ | normal/build |
| `zed-async-tar` | 0.5.0-zed | `MIT/Apache-2.0` | crates.io | https://github.com/dignifiedquire/async-tar | normal/build |
| `zed-font-kit` | 0.14.1-zed | `MIT OR Apache-2.0` | crates.io | https://github.com/servo/font-kit | normal/build |
| `zed-reqwest` | 0.12.15-zed | `MIT OR Apache-2.0` | crates.io | https://github.com/seanmonstar/reqwest | normal/build |
| `zed-scap` | 0.0.8-zed | `MIT` | crates.io | https://github.com/helmerapp/scap | normal/build |
| `zed-xim` | 0.4.0-zed | `MIT` | crates.io | https://github.com/Riey/xim-rs | normal/build |
| `zeno` | 0.3.3 | `Apache-2.0 OR MIT` | crates.io | https://github.com/dfrg/zeno | normal/build |
| `zerocopy` | 0.8.66 | `BSD-2-Clause OR Apache-2.0 OR MIT` | crates.io | https://github.com/google/zerocopy | normal/build |
| `zerocopy-derive` | 0.8.66 | `BSD-2-Clause OR Apache-2.0 OR MIT` | crates.io | https://github.com/google/zerocopy | normal/build |
| `zerofrom` | 0.1.8 | `Unicode-3.0` | crates.io | https://github.com/unicode-org/icu4x | normal/build |
| `zerofrom-derive` | 0.1.8 | `Unicode-3.0` | crates.io | https://github.com/unicode-org/icu4x | normal/build |
| `zeroize` | 1.9.2 | `Apache-2.0 OR MIT` | crates.io | https://github.com/RustCrypto/utils | normal/build |
| `zeroize_derive` | 1.5.0 | `Apache-2.0 OR MIT` | crates.io | https://github.com/RustCrypto/utils | normal/build |
| `zerotrie` | 0.2.5 | `Unicode-3.0` | crates.io | https://github.com/unicode-org/icu4x | normal/build |
| `zerovec` | 0.11.9 | `Unicode-3.0` | crates.io | https://github.com/unicode-org/icu4x | normal/build |
| `zerovec-derive` | 0.11.7 | `Unicode-3.0` | crates.io | https://github.com/unicode-org/icu4x | normal/build |
| `zip` | 9.9.0 | `MIT` | crates.io | https://github.com/zip-rs/zip2 | normal/build |
| `zlib-rs` | 0.6.9 | `Zlib` | crates.io | https://github.com/trifectatechfoundation/zlib-rs | normal/build |
| `zmij` | 1.0.23 | `MIT` | crates.io | https://github.com/dtolnay/zmij | normal/build |
| `zopfli` | 0.8.4 | `Apache-2.0` | crates.io | https://github.com/zopfli-rs/zopfli | normal/build |
| `zruntime` | 0.2.4 | `MIT` | crates.io | https://github.com/z-galaxy/zruntime | normal/build |
| `zune-core` | 0.5.4 | `MIT OR Apache-2.0 OR Zlib` | crates.io | https://github.com/etemesi254/zune-image | normal/build |
| `zune-inflate` | 0.2.54 | `MIT OR Apache-2.0 OR Zlib` | crates.io | https://github.com/etemesi254/zune-image/tree/main/zune-inflate | normal/build |
| `zune-jpeg` | 0.5.15 | `MIT OR Apache-2.0 OR Zlib` | crates.io | https://github.com/etemesi254/zune-image/tree/dev/crates/zune-jpeg | normal/build |
| `zvariant` | 5.15.1 | `MIT` | crates.io | https://github.com/z-galaxy/zbus/ | normal/build |
| `zvariant_derive` | 5.15.1 | `MIT` | crates.io | https://github.com/z-galaxy/zbus/ | normal/build |
| `zvariant_utils` | 4.2.0 | `MIT` | crates.io | https://github.com/z-galaxy/zbus/ | normal/build |

## License expression summary (external deps)

| License expression | Count |
| --- | ---: |
| `MIT OR Apache-2.0` | 416 |
| `MIT` | 212 |
| `Apache-2.0 OR MIT` | 88 |
| `MIT/Apache-2.0` | 42 |
| `Apache-2.0` | 36 |
| `MPL-2.0` | 32 |
| `Unicode-3.0` | 18 |
| `Zlib OR Apache-2.0 OR MIT` | 18 |
| `BSD-3-Clause` | 10 |
| `MIT OR Apache-2.0 OR Zlib` | 9 |
| `Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT` | 7 |
| `BSD-2-Clause` | 7 |
| `Unlicense OR MIT` | 7 |
| `Apache-2.0/MIT` | 6 |
| `Zlib` | 5 |
| `Apache-2.0 OR ISC OR MIT` | 4 |
| `MIT / Apache-2.0` | 4 |
| `ISC` | 3 |
| `(MIT OR Apache-2.0) AND Unicode-3.0` | 2 |
| `BSD-2-Clause OR Apache-2.0 OR MIT` | 2 |
| `BSD-3-Clause OR Apache-2.0` | 2 |
| `BSD-3-Clause OR MIT OR Apache-2.0` | 2 |
| `BSL-1.0` | 2 |
| `CC0-1.0` | 2 |
| `CC0-1.0 OR MIT-0 OR Apache-2.0` | 2 |
| `MIT OR Apache-2.0 OR LGPL-2.1-or-later` | 2 |
| `MIT OR Zlib OR Apache-2.0` | 2 |
| `Unlicense/MIT` | 2 |
| `(Apache-2.0 OR MIT) AND BSD-3-Clause` | 1 |
| `(MIT OR Apache-2.0) AND NCSA` | 1 |
| `(MIT OR Apache-2.0) AND OFL-1.1 AND Ubuntu-font-1.0` | 1 |
| `0BSD OR Apache-2.0` | 1 |
| `0BSD OR MIT OR Apache-2.0` | 1 |
| `Apache-2.0 / MIT` | 1 |
| `Apache-2.0 AND ISC` | 1 |
| `Apache-2.0 AND MIT` | 1 |
| `Apache-2.0 OR BSL-1.0` | 1 |
| `Apache-2.0 OR GPL-2.0-only` | 1 |
| `Apache-2.0 WITH LLVM-exception` | 1 |
| `BSD-2-Clause OR MIT OR Apache-2.0` | 1 |
| `CC0-1.0 OR Apache-2.0` | 1 |
| `CDLA-Permissive-2.0` | 1 |
| `Zlib OR MIT OR Apache-2.0` | 1 |


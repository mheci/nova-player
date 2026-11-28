# Third-party license and distribution audit

Audit date: 2026-11-28  
Scope: Windows x64 portable ZIP at `dist\NovaPlayer-0.1.0.zip`, current `Cargo.toml` and `Cargo.lock`, runtime integration, fonts, icons and release documentation.  
Method: read-only static review. No GUI was launched. No source or packaging files were changed. This report is not legal advice.

> **Historical snapshot notice (2026-11-28, later same day):** Nova Player was
> relicensed from `GPL-2.0-or-later` to **MIT** after this audit, and the copied
> mpv manual prose was removed from `src/mpv_options.rs` (only factual option
> names/args/choices remain). Statements below about the project's GPL
> declaration, `mpv-options.rst` being shipped, or a combined GPL binary describe
> the audited snapshot, not the current tree. The external-tool notes for
> FFmpeg/mpv/yt-dlp, the transitive crate inventory, and the requirement to
> include third-party notices remain relevant. Re-run a license audit against
> the final MIT release before public distribution.

## Release verdict

**Do not redistribute the current archive yet.** The dependency licenses are mostly permissive, but the release is missing several required distribution materials and has unresolved compatibility questions.

Blocking items:

1. The archive has no full GPL license text, project copyright notice, third-party license texts or source offer.
2. The combined binary includes Apache-2.0-only crates. GPLv2-only is incompatible with Apache-2.0. The project declaration permits GPLv3, so the distributed combined work should clearly select GPLv3 or later unless those dependencies are removed or separately licensed.
3. Twelve Symphonia crates are MPL-2.0. Their source must be made available when the executable is distributed.
4. egui fallback fonts and the egui icon font are embedded in the EXE. `docs/THIRD-PARTY.md` incorrectly says no third-party fonts are embedded.
5. The exact FFmpeg, mpv and yt-dlp builds are user-controlled and unknown. The current ZIP does not bundle them, but any future bundle needs a separate review.
6. The checked-in EXE predates current source edits. Rebuild before producing release notices or a source offer.

## Inventory scope and verification

`Cargo.lock` is version 4 and contains 352 package entries. The Windows x64 MSVC graph selected with:

```text
cargo tree --locked --offline --target x86_64-pc-windows-msvc --edges normal,build --prefix none
```

contains 207 packages including `nova-player`, so 206 third-party crates:

- 187 normal dependencies, marked `R` below. Treat these as linked or runtime components unless a binary-level SBOM proves otherwise.
- 9 normal-edge proc-macro crates, marked `P`. These run at build time and are not shipped as executable components.
- 10 crates reachable only through build edges, marked `B`. These are build-time dependencies. One of them, `rustversion`, is itself a proc macro.

Versions in this report come from `Cargo.lock`. License expressions come from the exact locked crate metadata retrieved with `cargo metadata --locked --offline` and the cached crate manifests. All 206 third-party packages in the Windows graph have a license expression. No Rust license is unknown. This does not verify every upstream license file or resolve legal interpretation questions.

The other 145 lockfile entries are not selected for this Windows target. In particular, `r-efi 6.0.0`, whose expression includes an LGPL alternative, is not in the Windows graph.

### License family summary

| Family | Windows graph components | Distribution concern |
| --- | --- | --- |
| MIT, Apache-2.0, BSD, ISC, Zlib, Unlicense, CC0, MIT-0, 0BSD and CDLA-Permissive-2.0 | Most of the 206 third-party crates | Preserve applicable copyright and permission notices. Keep full `AND`/`OR` expressions. |
| MPL-2.0 | Twelve Symphonia 0.5.5 crates through rodio | Make exact Covered Software source available and include MPL notices. |
| GPL | Nova Player, copied mpv documentation, optional GPL alternative in self_cell | Full GPL text and corresponding source. Select Apache-2.0 for self_cell. |
| LGPL | No crate in the Windows graph. External FFmpeg and special mpv builds may use LGPL | Exact external build and distribution model must be reviewed. |
| Unicode-3.0 | unicode-ident 1.0.27 and unicode-properties 0.1.5 | Include Unicode license text plus permissive notices. |
| Font licenses | epaint_default_fonts 0.37.0, with embedded Hack, Ubuntu Light and egui-icons | Include Ubuntu Font Licence, MIT, Bitstream Vera and emoji-icon-font notices. |
| Unknown | No Rust license expression is unknown. FFmpeg, mpv, yt-dlp and Windows font build versions are unknown | Record exact external builds before bundling or making version-specific claims. |

## Component and distribution table

| Component | Version | License | Role | Distribution status | Action needed |
| --- | --- | --- | --- | --- | --- |
| Nova Player | 0.1.0 | `GPL-2.0-or-later` | Application | `nova-player.exe` is bundled | Select and state GPLv3 or later for the combined binary, add copyright and full license text, and provide corresponding source or a compliant written offer. |
| eframe | 0.37.0 | `MIT OR Apache-2.0` | Window, renderer and application framework | Normal dependency, compiled into the EXE | Include the selected permissive license and copyright notices. |
| egui | 0.37.0 | `MIT OR Apache-2.0` | UI widgets and text layout | Normal dependency, compiled into the EXE | Include notices. |
| epaint_default_fonts | 0.37.0 | `(MIT OR Apache-2.0) AND OFL-1.1 AND Ubuntu-font-1.0` | Embedded fallback fonts and egui icon font | Font bytes are embedded in the EXE | Include Ubuntu Font Licence, Hack MIT and Bitstream Vera notices, and the emoji-icon-font MIT notice. Noto Emoji is feature-gated off in this build. |
| wgpu family | 30.0.2 | `MIT OR Apache-2.0` | Graphics abstraction and rendering | Normal dependencies, compiled into the EXE | Include notices for every locked wgpu crate. |
| rodio | 0.23.0 | `MIT OR Apache-2.0` | Audio output | Normal dependency, compiled into the EXE | Include notices and the MPL materials for its Symphonia dependencies. |
| Symphonia family | 0.5.5 | `MPL-2.0` | Audio demuxing and decoding through rodio | Twelve normal dependencies, compiled into the EXE | Include MPL-2.0 text, preserve notices, and make the exact Symphonia source available with clear download instructions. |
| ffmpeg-sidecar | 2.7.0 | `MIT` | Locates and spawns FFmpeg and ffprobe | Normal dependency, compiled into the EXE | Include MIT notice. Disable its unused default download feature or document why it remains enabled. |
| rfd | 0.18.0 | `MIT` | Native file and folder dialogs | Normal dependency, compiled into the EXE | Include MIT notice. |
| windows | 0.62.2 | `MIT OR Apache-2.0` | Win32 bindings for Mica, DWM and overlay windows | Normal dependency, compiled into the EXE | Include notices. |
| raw-window-handle | 0.6.2 | `MIT OR Apache-2.0 OR Zlib` | HWND access | Normal dependency, compiled into the EXE | Include the chosen license notice. |
| serde and serde_json | 1.0.229 and 1.0.154 | `MIT OR Apache-2.0` | Settings persistence and mpv JSON IPC | Normal dependencies, compiled into the EXE | Include notices. |
| self_cell | 1.3.0 | `Apache-2.0 OR GPL-2.0-only` | Font data internals through epaint | Normal dependency, compiled into the EXE | Select and document Apache-2.0. Do not accidentally choose the GPLv2-only alternative. |
| FFmpeg and ffprobe | Unknown, user-installed | LGPL-2.1-or-later by default; GPL-2.0-or-later when GPL options are enabled; nonfree builds are not redistributable | Required external native-backend tools | Not bundled. Located on `PATH` or through ffmpeg-sidecar discovery | Record supported versions and build configuration. If bundled, pin the exact build, include its license and corresponding source, and review external libraries and codec patents. |
| mpv | Unknown, user-installed | GPL-2.0-or-later by default. A special `-Dgpl=false` build can be LGPL-2.1-or-later, but upstream does not recommend LGPL mode for the CLI | Optional external playback backend | Not bundled. Launched as a separate process over JSON IPC | Verify the exact third-party build before making license claims. If bundled, include license and corresponding source. |
| yt-dlp | Unknown, user-installed | Unlicense | Optional external URL metadata and stream resolver | Not bundled. Launched as a separate process, or called by mpv | Add it to `docs/THIRD-PARTY.md`. If bundled, include the Unlicense text and record the version. |
| Segoe UI | Unknown, Windows version dependent | Proprietary Microsoft/Agfa Monotype font | UI text | Read from `C:\Windows\Fonts` at runtime. Not bundled | Do not redistribute the font. Document the Windows system-font dependency. |
| Segoe Fluent Icons | Unknown, Windows version dependent | Proprietary Microsoft font | Transport and chrome glyphs | Read from `C:\Windows\Fonts` at runtime. Not bundled. Windows 10 does not include it by default | Do not redistribute the font. Keep a fallback and review glyph/trademark use with counsel if needed. |
| Nova icon assets | No separate version | No separate declaration; treated as part of Nova Player, ownership unconfirmed | App icon and artwork | `nova.ico`, `nova.png` and `nova.rgba` are in the ZIP. `nova.rgba` is also embedded in the EXE | Confirm project ownership and add a copyright notice. No third-party artwork was found. |
| mpv option documentation | Exact mpv version/commit unknown | mpv documentation is GPLv2+ by default | Generated option descriptions in `src/mpv_options.rs` and source text in `mpv-options.rst` | Text is compiled into the EXE and the source file belongs in the source offer | Record the exact mpv source version/commit, preserve GPL attribution, and include the generated source and input manual in corresponding source. |

## Embedded fonts and icon assets

The current feature set enables `eframe/default_fonts`, which enables `egui/default_fonts` and `epaint/default_fonts`. `FontDefinitions::default()` therefore embeds these fonts:

| Embedded asset | Source | License | Current status | Required notice material |
| --- | --- | --- | --- | --- |
| Hack Regular | `epaint_default_fonts 0.37.0` | MIT for Hack work, Bitstream Vera License for inherited portions, DejaVu work public domain | Embedded | `Hack-Regular.txt`, including both MIT and Bitstream Vera texts and copyright/trademark notices. |
| Ubuntu Light | `epaint_default_fonts 0.37.0` | Ubuntu Font Licence 1.0 | Embedded | `UFL.txt` and the font copyright notice, `Copyright 2011 Canonical Ltd.` |
| egui-icons | Subset of emoji-icon-font in `epaint_default_fonts 0.37.0` | MIT | Embedded unconditionally | `emoji-icon-font-mit-license.txt`, `Copyright (c) 2014 John Slegers`. |
| Noto Emoji | `epaint_default_fonts 0.37.0` | SIL OFL 1.1 | Not embedded because `monochrome_emoji_fonts` is off | Keep the OFL text if this feature is enabled later. Including it now is conservative but not required for the current font set. |

The Nova icon is generated by `assets/make_icon.ps1` from original geometry and solid colors. No third-party image or icon source was found. `src/main.rs` embeds `assets/nova.rgba` with `include_bytes!`, so the README and brand documentation statements that the icon is not embedded are stale.

`docs/THIRD-PARTY.md` also says no third-party fonts are embedded. That is false for the egui fallback fonts and egui icon font. A correct statement would distinguish Windows fonts, which are not bundled, from egui fallback fonts, which are embedded.

Segoe UI and Segoe Fluent Icons are different from the MIT-licensed Fluent UI System Icons SVG repository. Nova uses the proprietary `SegoeIcons.ttf` font through private-use codepoints. It does not bundle the MIT SVG set. Microsoft's font FAQ permits use of installed Windows fonts to render content but generally prohibits redistribution or embedding them in applications.

## License findings

### 1. Project GPL declaration is consistent but incomplete

`Cargo.toml`, `README.md`, `docs/THIRD-PARTY.md`, `docs/RELEASE.md` and the staged `LICENSE.txt` all identify `GPL-2.0-or-later`. The declaration is consistent.

The distribution materials are not complete:

- There is no root `LICENSE`, `LICENSE.txt`, `COPYING` or `NOTICE` file.
- The only license file is `dist\NovaPlayer-0.1.0\LICENSE.txt`, a four-line SPDX notice with a web link.
- `tools/build.ps1` recreates that incomplete notice on every package run.
- No project copyright holder or copyright years are declared in the package metadata or release notice.
- The ZIP contains neither corresponding source nor a written source offer.
- The README and release guide correctly warn that the full GPL text must be added before redistribution.

For a GPLv2 distribution, section 3 requires complete corresponding source, a qualifying written offer, or the permitted pass-through offer information. GPLv3 section 6 has parallel object-code distribution requirements. A web link to a license page is not a substitute. The source package should include the exact source revision, `Cargo.toml`, `Cargo.lock`, `src/`, `assets/`, tests, build and generation scripts, `mpv-options.rst`, documentation, the exact crate sources or a complete locked source bundle, and all required third-party license materials.

### 2. GPLv2-only does not fit the Apache-2.0-only dependencies

The project is `GPL-2.0-or-later`, so it may select GPLv3. That matters because Apache-2.0 is incompatible with GPLv2-only but compatible with GPLv3.

The Windows graph contains these Apache-2.0-only normal dependencies:

- `codespan-reporting 0.13.1`
- `cpal 0.18.2`
- `glutin_wgl_sys 0.6.1`
- `spirv 0.4.0+sdk-1.4.341.0`
- `unicode-general-category 1.1.0`
- `winit 0.30.13`
- `zopfli 0.8.4`

It also contains Apache-2.0-only build dependencies `gl_generator 0.14.0` and `khronos_api 3.1.0`.

Recommended resolution: distribute the combined Nova binary under GPLv3 or later, include the GPLv3 text, and keep the `GPL-2.0-or-later` source declaration if desired. If maintainers require GPLv2-only, they must remove or replace the Apache-only components or obtain separate compatible licenses. Counsel should approve the final wording.

### 3. MPL-2.0 Symphonia components need source availability

The following locked crates are MPL-2.0 and are normal dependencies through `rodio 0.23.0`:

- `symphonia 0.5.5`
- `symphonia-bundle-flac 0.5.5`
- `symphonia-bundle-mp3 0.5.5`
- `symphonia-codec-aac 0.5.5`
- `symphonia-codec-pcm 0.5.5`
- `symphonia-codec-vorbis 0.5.5`
- `symphonia-core 0.5.5`
- `symphonia-format-isomp4 0.5.5`
- `symphonia-format-ogg 0.5.5`
- `symphonia-format-riff 0.5.5`
- `symphonia-metadata 0.5.5`
- `symphonia-utils-xiph 0.5.5`

MPL-2.0 section 3.2 requires Covered Software in executable form to be made available in source form and requires recipients to be told how to obtain it. The larger work may use another license, but the MPL source rights must remain intact. Include the MPL text and a source location for these exact versions. Do not label the entire dependency set simply `MIT`.

### 4. Other copyleft and alternative-license entries

- `self_cell 1.3.0` is `Apache-2.0 OR GPL-2.0-only`. Select Apache-2.0 in the notice inventory.
- `r-efi 6.0.0` is `MIT OR Apache-2.0 OR LGPL-2.1-or-later`, but it is not selected for Windows x64. Revisit if a UEFI target is added.
- `src/mpv_options.rs` is generated from mpv's GPL-licensed manual. This is copied documentation, not merely process invocation. Record the source version and preserve the GPL notice.
- No LGPL-governed crate is in the Windows graph. FFmpeg and special mpv builds remain external LGPL/GPL questions.

### 5. Notice obligations remain for permissive crates

Most crates use MIT, Apache-2.0, BSD, ISC, Zlib, Unlicense, CC0, MIT-0, 0BSD or CDLA-Permissive-2.0. Many of these licenses require copyright and permission notices to be preserved. GPL licensing of Nova does not erase those obligations.

The current `THIRD-PARTY.md` lists only direct crates and roles. It has no license expressions, exact locked versions, copyright notices or license texts. It also omits yt-dlp from the runtime list.

Generate a `THIRD-PARTY-NOTICES.txt` from the final lockfile rather than maintaining it by hand. A release tool such as `cargo-about` can collect crate licenses and notices. Preserve full expressions, especially entries with `AND`, such as:

- `ring 0.17.14`: `Apache-2.0 AND ISC`
- `encoding_rs 0.8.44`: `(Apache-2.0 OR MIT) AND BSD-3-Clause`
- `unicode-ident 1.0.27` and `unicode-properties 0.1.5`: `(MIT OR Apache-2.0) AND Unicode-3.0`
- `epaint_default_fonts 0.37.0`: code and font licenses combined with `AND`

`cfg_aliases 0.2.2` includes `notices.md` with a third-party MIT notice for code derived from Tectonic. It is build-only here, so it is not normally needed in the binary notice file, but it should remain intact in any source or build-tool distribution.

### 6. Duplicate crate versions are not a conflict, but need separate notices

The Windows graph contains seven duplicated crate names:

| Crate | Locked versions | License comparison |
| --- | --- | --- |
| bitflags | 1.3.2, 2.13.2 | Legacy `MIT/Apache-2.0` and `MIT OR Apache-2.0`; same permissive family |
| getrandom | 0.2.17, 0.4.3 | Both `MIT OR Apache-2.0` |
| hashbrown | 0.16.1, 0.17.2 | Both `MIT OR Apache-2.0` |
| miniz_oxide | 0.8.9, 0.9.1 | Both `MIT OR Zlib OR Apache-2.0` |
| rustc-hash | 1.1.0, 2.1.3 | Legacy `Apache-2.0/MIT` and `Apache-2.0 OR MIT`; same permissive family |
| syn | 2.0.119, 3.0.10 | Both `MIT OR Apache-2.0` |
| windows-sys | 0.52.0, 0.61.2 | Both `MIT OR Apache-2.0` |

No conflicting license family was found among these duplicates. The notice generator must still keep each version and checksum because upstream notices can differ between releases.

### 7. External process invocation does not by itself relicense the tools

Nova launches FFmpeg, ffprobe, mpv and yt-dlp as separate processes. It does not link FFmpeg or libmpv into `nova-player.exe`. On that architecture, merely invoking a user-installed tool does not make Nova a derivative of that tool or change the tool's license. The tools remain separate works with their own terms. FFmpeg's LGPL linking checklist addresses programs linked to FFmpeg libraries, not this subprocess model. A future switch to FFmpeg or libmpv DLL linking would require a new review of dynamic linking, relinking materials, exact source and notices.

Distribution changes the analysis:

- If Nova ships FFmpeg, mpv or yt-dlp binaries, the distributor must comply with each exact build's license. A packaged yt-dlp executable may also contain third-party Python dependencies that need their own review.
- If Nova downloads a tool at runtime, the download source, version and license must be controlled and documented.
- If a third party places tools beside Nova and redistributes the combined folder, that party needs its own review.
- mpv's upstream copyright file notes that linked libraries, including GPL-built FFmpeg, can affect the final mpv license even when mpv itself uses LGPL mode.
- Installation links and winget instructions should be described as third-party installation, not as Nova-provided binaries.

`ffmpeg-sidecar 2.7.0` enables its default `download_ffmpeg` feature. On Windows that feature points at an unpinned Gyan.dev `ffmpeg-release-essentials.zip`. Nova does not call `auto_download`, and the build script does not download FFmpeg. The feature still expands the selected graph with `ureq`, `rustls`, `zip` and related crates. The smallest cleanup is:

```toml
ffmpeg-sidecar = { version = "2.7", default-features = false }
```

This is a recommendation only. No manifest was edited during this audit.

### 8. FFmpeg build and codec patent questions

FFmpeg's default license is LGPL-2.1-or-later. Optional GPL parts change the combined FFmpeg license to GPL-2.0-or-later. `--enable-nonfree` can produce an unredistributable build. External libraries can also change the result.

The current project does not identify a required FFmpeg version, vendor, build hash or configure line. That is acceptable only while FFmpeg remains a user-installed requirement and the release does not claim a specific bundled build. If FFmpeg is bundled later, record at least:

- Exact version, vendor, URL and SHA256.
- License result and whether `--enable-gpl`, `--enable-version3` or `--enable-nonfree` was used.
- Configure command and all linked external libraries.
- Exact corresponding source and any modification diff.
- License and source materials for the executable itself.

FFmpeg's own legal page states that it cannot determine whether supported algorithms are patented and notes that standards such as H.264 and MPEG-4 may implicate patent rights. Commercial distribution, supported codec lists and target jurisdictions need patent counsel. The GPL/LGPL grants are copyright licenses, not codec patent licenses.

### 9. Windows fonts and Fluent icon glyphs

The app reads `segoeui.ttf` and `SegoeIcons.ttf` from `C:\Windows\Fonts` at runtime. Neither file is in the ZIP or embedded by Nova. Microsoft's font FAQ allows installed fonts to render screen content but generally prohibits redistributing them or embedding them in applications.

Segoe Fluent Icons ships with Windows 11, not Windows 10 by default. The existing egui fallback avoids a hard failure when the font is absent, but the icon set changes. Document that behavior. Do not solve it by copying `SegoeIcons.ttf` into the archive without a separate font license.

The MIT-licensed Fluent UI System Icons repository is a possible alternative source of icon assets, but it is not what the current code uses. Any switch should preserve accessibility labels and visual consistency.

## Current ZIP contents

The checked-in ZIP has 12 entries:

- `nova-player.exe`
- `README.md`
- `LICENSE.txt`
- `THIRD-PARTY.md`
- `docs/BRAND.md`
- `docs/DESIGN.md`
- `docs/THIRD-PARTY.md`
- `docs/YOUTUBE.md`
- `assets/make_icon.ps1`
- `assets/nova.ico`
- `assets/nova.png`
- `assets/nova.rgba`

It contains no FFmpeg, ffprobe, mpv or yt-dlp binaries and no Windows font files. That matches the documented external-dependency model.

It is missing:

- Full chosen GPL license text and project copyright notice.
- Third-party license texts and copyright notices.
- MPL-2.0 text and Symphonia source instructions.
- Embedded font notices.
- Corresponding source or a written offer.
- `Cargo.lock` or a generated SBOM for exact binary provenance.
- A current, rebuilt EXE. Current source files are newer than the checked-in EXE, and `docs/RELEASE.md` already describes the ZIP as a stale snapshot.

## Actionable fixes

| Priority | Fix | Files or release step |
| --- | --- | --- |
| P0 | Choose GPLv3 or later for the combined binary unless Apache-only dependencies are removed or separately licensed. Add the full chosen GPL text, copyright holder, years, warranty notice and contact information. | New root `LICENSE` or `LICENSE.txt`; `Cargo.toml`; `README.md`; `tools/build.ps1` |
| P0 | Provide complete corresponding source for the exact release, or a counsel-approved written offer. Include build scripts, lockfile, generated mpv option source and input manual. | New `SOURCE-OFFER.md` or source archive; release publishing step |
| P0 | Generate and ship `THIRD-PARTY-NOTICES.txt` from the final lockfile. Include permissive notices, MPL-2.0, Unicode-3.0, Zlib, BSD, ISC and font materials. | Release tooling; `docs/THIRD-PARTY.md`; ZIP staging |
| P0 | Make Symphonia 0.5.5 source available and state where recipients can obtain it. | `THIRD-PARTY-NOTICES.txt`; source archive or source URL |
| P0 | Rebuild the EXE after current source edits, then regenerate notices and source materials from that exact build. | `tools/build.ps1`; CI release job |
| P1 | Disable `ffmpeg-sidecar` default features if the download API is not intended. This removes the unused download/network/archive feature path. | `Cargo.toml` |
| P1 | Add yt-dlp to the runtime dependency list with Unlicense and user-installed status. Replace direct-crate requirement ranges with exact locked versions or link to the generated SBOM. | `docs/THIRD-PARTY.md` |
| P1 | Correct the font and icon statements. Say that Windows fonts are not bundled, egui fallback fonts are embedded, and the Nova RGBA icon is embedded. | `README.md`; `docs/BRAND.md`; `docs/THIRD-PARTY.md`; `docs/DESIGN.md` |
| P1 | Record the exact mpv manual version/commit used to generate `src/mpv_options.rs`, and add GPL attribution. | `src/mpv_options.rs`; `mpv-options.rst`; `tools/gen_mpv_options.py`; notices |
| P1 | Make packaging fail if the full license, notices or source-offer files are absent. Copy `Cargo.lock` and the generated notice inventory into the ZIP. | `tools/build.ps1` |
| P2 | Add a CI license/SBOM check using the final lockfile. Review new licenses and duplicate versions on every dependency update. | CI workflow and release tooling |
| P2 | If external tools are ever bundled, pin their exact versions and hashes and add their license/source packages before release. | Future packaging design |

## Questions for counsel

1. Should the distributed combined work explicitly select GPLv3, and is the proposed source-offer language sufficient for the release channel?
2. Does the copied mpv option documentation require any attribution beyond the project's GPL notice and source provenance?
3. Do the winget links and user-install instructions remain mere third-party references, or does any planned download/bundle step change that conclusion?
4. Which codec patent licenses or territorial restrictions apply to the supported commercial use cases?
5. Are the Segoe Fluent Icons glyphs and Windows-blue visual treatment acceptable under Microsoft's font, icon and trademark terms?
6. Who owns the Nova source and generated icon, and what copyright notice should be used?

## Complete locked Rust inventory for the Windows graph

Action codes:

- `A1`: Include the applicable license text and copyright/permission notices in `THIRD-PARTY-NOTICES.txt`; preserve them in source distributions.
- `A2`: Include MPL-2.0 text, preserve notices and make exact Symphonia source available.
- `A3`: Include all embedded-font notices listed above.
- `A4`: Select Apache-2.0 for `self_cell` and include its notice.
- `A5`: Include Unicode-3.0 license text plus the permissive notices.
- `A6`: Build-time or proc-macro component. Normally not included in the binary notice file; preserve licenses in source/build-tool distributions.
- `R`: Normal dependency. Treat as linked/runtime unless binary analysis proves otherwise.
- `P`: Proc-macro dependency. Build-time only.
- `B`: Build-edge dependency. Build-time only.

| Component(s) | Locked version(s) | License | Role | Distribution status | Action |
| --- | --- | --- | --- | --- | --- |
| gl_generator, khronos_api | 0.14.0, 3.1.0 | Apache-2.0 | B | Build-only | A6 |
| autocfg | 1.5.1 | Apache-2.0 OR MIT | B | Build-only | A6 |
| cfg_aliases, xml-rs | 0.2.2, 0.8.29 | MIT | B | Build-only | A6 |
| cc, find-msvc-tools, rustversion, shlex | 1.11.3, 0.1.15, 1.0.23, 2.0.1 | MIT OR Apache-2.0 | B | Build-only | A6 |
| version_check | 0.9.5 | MIT/Apache-2.0 | B | Build-only | A6 |
| multiversion_no_op, zeroize_derive | 1.0.0, 1.5.0 | Apache-2.0 OR MIT | P | Proc-macro, build-time only | A6 |
| zerocopy-derive | 0.8.66 | BSD-2-Clause OR Apache-2.0 OR MIT | P | Proc-macro, build-time only | A6 |
| document-features, serde_derive, thiserror-impl, windows-implement, windows-interface | 0.2.12, 1.0.229, 2.0.21, 0.60.2, 0.59.3 | MIT OR Apache-2.0 | P | Proc-macro, build-time only | A6 |
| bytemuck_derive | 1.12.1 | Zlib OR Apache-2.0 OR MIT | P | Proc-macro, build-time only | A6 |
| encoding_rs | 0.8.44 | (Apache-2.0 OR MIT) AND BSD-3-Clause | R | Normal dependency, treat as linked | A1 |
| epaint_default_fonts | 0.37.0 | (MIT OR Apache-2.0) AND OFL-1.1 AND Ubuntu-font-1.0 | R | Embedded in EXE | A3 |
| unicode-ident, unicode-properties | 1.0.27, 0.1.5 | (MIT OR Apache-2.0) AND Unicode-3.0 | R | Normal dependency, treat as linked | A5 |
| adler2 | 2.0.1 | 0BSD OR MIT OR Apache-2.0 | R | Normal dependency, treat as linked | A1 |
| codespan-reporting, cpal, glutin_wgl_sys, spirv, unicode-general-category, winit, zopfli | 0.13.1, 0.18.2, 0.6.1, 0.4.0+sdk-1.4.341.0, 1.1.0, 0.30.13, 0.8.4 | Apache-2.0 | R | Normal dependencies, treat as linked | A1 |
| ring | 0.17.14 | Apache-2.0 AND ISC | R | Normal dependency, treat as linked | A1 |
| dpi | 0.1.2 | Apache-2.0 AND MIT | R | Normal dependency, treat as linked | A1 |
| self_cell | 1.3.0 | Apache-2.0 OR GPL-2.0-only | R | Normal dependency, treat as linked | A4 |
| rustls | 0.23.46 | Apache-2.0 OR ISC OR MIT | R | Normal dependency, treat as linked | A1 |
| bit-set, bit-vec, color, equivalent, fearless_simd, indexmap, kurbo, linebender_resource_handle, nohash-hasher, peniko, pin-project-lite, rustc-hash | 0.10.0, 0.9.1, 0.3.3, 1.0.3, 0.4.1, 2.14.2, 0.13.1, 0.1.1, 0.2.0, 0.6.1, 0.2.18, 2.1.3 | Apache-2.0 OR MIT | R | Normal dependencies, treat as linked | A1 |
| uuid, vello_common, vello_cpu, zeroize | 1.29.3, 0.2.0, 0.2.0, 1.9.2 | Apache-2.0 OR MIT | R | Normal dependencies, treat as linked | A1 |
| rustc-hash | 1.1.0 | Apache-2.0/MIT | R | Normal dependency, treat as linked | A1 |
| zerocopy | 0.8.66 | BSD-2-Clause OR Apache-2.0 OR MIT | R | Normal dependency, treat as linked | A1 |
| subtle | 2.6.1 | BSD-3-Clause | R | Normal dependency, treat as linked | A1 |
| moxcms, pxfm | 0.8.1, 0.1.30 | BSD-3-Clause OR Apache-2.0 | R | Normal dependencies, treat as linked | A1 |
| constant_time_eq | 0.6.2 | CC0-1.0 OR MIT-0 OR Apache-2.0 | R | Normal dependency, treat as linked | A1 |
| webpki-roots | 1.0.12 | CDLA-Permissive-2.0 | R | Normal dependency, treat as linked | A1 |
| libloading, rustls-webpki, untrusted | 0.8.9, 0.103.17, 0.9.0 | ISC | R | Normal dependencies, treat as linked | A1 |
| bytes, extended, ffmpeg-sidecar, harfrust, libm, ordered-float, rfd, simd-adler32, tracing, tracing-core, zip, zmij | 1.12.2, 0.1.0, 2.7.0, 0.12.0, 0.2.16, 5.5.1, 0.18.0, 0.3.10, 0.1.44, 0.1.36, 9.8.2, 1.0.23 | MIT | R | Normal dependencies, treat as linked | A1 |
| accesskit, ahash, allocator-api2, anyhow, arrayvec, ash, base64, bitflags, bumpalo, cfg-if, chacha20, cpufeatures | 0.25.2, 0.8.14, 0.2.22, 1.0.105, 0.7.8, 0.38.0+1.3.281, 0.23.1, 2.13.2, 3.20.4, 1.0.5, 0.10.2, 0.3.1 | MIT OR Apache-2.0 | R | Normal dependencies, treat as linked | A1 |
| crc32fast, dasp_sample, ecolor, eframe, egui, egui-wgpu, egui-winit, either, emath, epaint, euclid, fdeflate | 1.5.6, 0.11.0, 0.37.0, 0.37.0, 0.37.0, 0.37.0, 0.37.0, 1.19.0, 0.37.0, 0.37.0, 0.22.14, 0.3.7 | MIT OR Apache-2.0 | R | Normal dependencies, treat as linked | A1 |
| flate2, font-types, getrandom, getrandom, gpu-allocator, half, hashbrown, hashbrown, http, httparse, image, itertools | 1.1.11, 0.12.7, 0.2.17, 0.4.3, 0.28.0, 2.7.1, 0.16.1, 0.17.2, 1.5.0, 1.10.1, 0.25.10, 0.15.0 | MIT OR Apache-2.0 | R | Normal dependencies, treat as linked | A1 |
| itoa, lazy_static, libc, litrs, lock_api, log, naga, naga-types, num-bigint, num-integer, num-rational, num-traits | 1.0.19, 1.5.1, 0.2.191, 1.1.0, 0.4.14, 0.4.35, 30.0.2, 30.0.2, 0.4.8, 0.1.47, 0.4.2, 0.2.19 | MIT OR Apache-2.0 | R | Normal dependencies, treat as linked | A1 |
| once_cell, parking_lot, parking_lot_core, percent-encoding, png, pollster, polycool, presser, proc-macro2, profiling, quote, rand | 1.21.4, 0.12.5, 0.9.12, 2.3.2, 0.18.1, 1.0.3, 0.4.0, 0.3.1, 1.0.107, 1.0.18, 1.0.47, 0.10.4 | MIT OR Apache-2.0 | R | Normal dependencies, treat as linked | A1 |
| rand_core, rand_distr, range-alloc, read-fonts, renderdoc-sys, rodio, rtrb, rustls-pki-types, scopeguard, serde, serde_core, serde_json | 0.10.1, 0.6.0, 0.1.5, 0.41.0, 1.1.0, 0.23.0, 0.3.6, 1.16.0, 1.2.0, 1.0.229, 1.0.229, 1.0.154 | MIT OR Apache-2.0 | R | Normal dependencies, treat as linked | A1 |
| simdutf8, skrifa, smallvec, smol_str, static_assertions, syn, syn, thiserror, typed-path, unicode-segmentation, unicode-width, ureq | 0.1.5, 0.44.0, 1.16.6, 0.2.2, 1.1.0, 2.0.119, 3.0.10, 2.0.21, 0.13.0, 1.13.3, 0.2.3, 3.5.2 | MIT OR Apache-2.0 | R | Normal dependencies, treat as linked | A1 |
| ureq-proto, utf8-zero, web-time, wgpu, wgpu-core, wgpu-core-deps-windows-linux-android, wgpu-hal, wgpu-naga-bridge, wgpu-types, windows, windows-collections, windows-core | 0.7.1, 0.8.1, 1.1.0, 30.0.2, 30.0.2, 30.0.2, 30.0.2, 30.0.2, 30.0.2, 0.62.2, 0.3.2, 0.62.2 | MIT OR Apache-2.0 | R | Normal dependencies, treat as linked | A1 |
| windows-future, windows-link, windows-numerics, windows-result, windows-strings, windows-sys, windows-sys, windows-targets, windows-threading, windows_x86_64_msvc | 0.3.2, 0.2.1, 0.3.1, 0.4.1, 0.5.1, 0.52.0, 0.61.2, 0.52.6, 0.2.1, 0.52.6 | MIT OR Apache-2.0 | R | Normal dependencies, treat as linked | A1 |
| cursor-icon, glow, raw-window-handle | 1.2.0, 0.17.0, 0.6.2 | MIT OR Apache-2.0 OR Zlib | R | Normal dependencies, treat as linked | A1 |
| miniz_oxide, miniz_oxide | 0.8.9, 0.9.1 | MIT OR Zlib OR Apache-2.0 | R | Normal dependencies, treat as linked | A1 |
| bitflags, core_detect, guillotiere, khronos-egl, type-map | 1.3.2, 1.0.0, 0.7.0, 6.0.0, 0.5.1 | MIT/Apache-2.0 | R | Normal dependencies, treat as linked | A1 |
| symphonia, symphonia-bundle-flac, symphonia-bundle-mp3, symphonia-codec-aac, symphonia-codec-pcm, symphonia-codec-vorbis, symphonia-core, symphonia-format-isomp4, symphonia-format-ogg, symphonia-format-riff, symphonia-metadata, symphonia-utils-xiph | 0.5.5, 0.5.5, 0.5.5, 0.5.5, 0.5.5, 0.5.5, 0.5.5, 0.5.5, 0.5.5, 0.5.5, 0.5.5, 0.5.5 | MPL-2.0 | R | Normal dependencies, treat as linked | A2 |
| byteorder-lite, memchr | 0.1.0, 2.8.3 | Unlicense OR MIT | R | Normal dependencies, treat as linked | A1 |
| foldhash, zlib-rs | 0.2.0, 0.6.9 | Zlib | R | Normal dependencies, treat as linked | A1 |
| bytemuck | 1.25.2 | Zlib OR Apache-2.0 OR MIT | R | Normal dependency, treat as linked | A1 |

## Sources consulted

Local evidence:

- `Cargo.toml`, `Cargo.lock`
- `README.md`, `docs/THIRD-PARTY.md`, `docs/RELEASE.md`, `docs/BRAND.md`, `docs/DESIGN.md`, `docs/YOUTUBE.md`
- `tools/build.ps1`, `assets/make_icon.ps1`
- `src/main.rs`, `src/theme.rs`, `src/mpv_options.rs`, `src/ytdlp.rs`
- `mpv-options.rst`
- Exact crate manifests in the local Cargo registry, including `epaint_default_fonts 0.37.0` and `ffmpeg-sidecar 2.7.0`

Upstream references:

- FFmpeg license and legal considerations: https://ffmpeg.org/legal.html
- FFmpeg license details: https://ffmpeg.org/doxygen/trunk/md_LICENSE.html
- mpv copyright and licensing: https://github.com/mpv-player/mpv/blob/master/Copyright
- yt-dlp license: https://github.com/yt-dlp/yt-dlp/blob/master/LICENSE
- GNU GPLv2: https://www.gnu.org/licenses/old-licenses/gpl-2.0.html
- GNU GPLv3: https://www.gnu.org/licenses/gpl-3.0.html
- FSF license compatibility list: https://gplv3.fsf.org/wiki/index.php/Compatible_licenses
- Mozilla Public License 2.0: https://mozilla.org/MPL/2.0/
- Apache License 2.0: https://www.apache.org/licenses/LICENSE-2.0
- Microsoft font redistribution FAQ: https://learn.microsoft.com/en-us/typography/fonts/font-faq
- Segoe Fluent Icons guidance: https://learn.microsoft.com/en-us/windows/apps/design/iconography/segoe-fluent-icons-font
- SIL Open Font License 1.1: https://openfontlicense.org/open-font-license-official-text/

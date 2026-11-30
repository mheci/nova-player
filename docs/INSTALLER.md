# Windows installer

`installer/nova.iss` builds Nova Player with an original Inno Setup 6 script. The
Setup installs the executable, license, docs and assets. By default it also
installs verified FFmpeg, mpv, yt-dlp and rqbit binaries under `tools\`. The portable
archive does not contain these tools.

The installer supports Windows 10 and 11 on x64-compatible systems. Mica still
requires Windows 11 22H2 or newer. Inno Setup 6.3 or newer is required because the
script uses the `x64compatible` architecture identifier. Tag-driven releases run
this same script through `.github/workflows/release.yml`; see
[RELEASE.md](RELEASE.md).

## Build

Prerequisites are the normal Rust build prerequisites, Inno Setup 6 and network
access for the first vendor fetch. Building does not need administrator rights.

```powershell
pwsh -NoProfile -ExecutionPolicy Bypass -File tools\fetch-vendor-tools.ps1
pwsh -NoProfile -ExecutionPolicy Bypass -File tools\build-installer.ps1
```

`build-installer.ps1` also calls the fetch script, so the first command is only
needed when validating or pre-warming the cache. The installer build runs
`tools\build.ps1`, including `cargo test`, stages the files, compiles the Setup
and prints its SHA256. Use `-SkipTests` or `-SkipBuild` when appropriate:

```powershell
pwsh -NoProfile -ExecutionPolicy Bypass -File tools\build-installer.ps1 -SkipTests
pwsh -NoProfile -ExecutionPolicy Bypass -File tools\build-installer.ps1 -SkipBuild
```

`-Version <version>` overrides the package version read from `Cargo.toml`. The
installer version must be numeric, such as `0.1.0` or `0.1.0.1`. Prerelease and
build suffixes are not accepted.

The script looks for `ISCC.exe` on `PATH`, then in `Program Files\Inno Setup 6`,
`Program Files (x86)\Inno Setup 6`, and the per-user
`%LOCALAPPDATA%\Programs\Inno Setup 6`. If it is missing, the script stops with
this manual installation hint and does not install anything:

```powershell
winget install JRSoftware.InnoSetup
```

Outputs:

| Artifact | Path |
| --- | --- |
| Verified vendor cache | `vendor\` |
| Installer source tree | `dist\NovaPlayer-Setup-<version>\` |
| Setup executable | `dist\NovaPlayer-Setup-<version>.exe` |

The portable archive remains `dist\NovaPlayer-<version>.zip`. The Setup uses
`lzma2/ultra64` compression, which can need roughly 750 MB of compiler memory.
Expect a large installer because Gyan's static FFmpeg full build dominates the
payload. Use the actual output file size when planning release hosting.

Latest automated release (v0.2.0, 2026-11-30):

| Artifact | Size | SHA256 |
| --- | ---: | --- |
| `NovaPlayer-Setup-0.2.0.exe` | 189,964,920 bytes (181.2 MiB) | `8DE2F01C04A3E29840E4AD414C13778011960A2E9326F66520BBFA9AD93B02B8` |
| `NovaPlayer-0.2.0.zip` (portable) | 3,541,742 bytes (3.4 MiB) | `53DFE50C5D8C11790DC23A91DAB4632F444FEF87A86CEF16654433108D1466B7` |

Built by the `Release` workflow (run
<https://github.com/mheci/nova-player/actions/runs/46337088825>) from commit
`6725034` with `/TASKS=bundledtools`; no administrator rights and no admin
install were used. The release is
<https://github.com/mheci/nova-player/releases/tag/v0.2.0>.

- Silent install to a temp directory succeeded (exit 0): 42 files /
  638,306,289 bytes including `nova-player.exe`, `tools\ffmpeg.exe`,
  `ffprobe.exe`, `mpv.exe`, `yt-dlp.exe`, `rqbit.exe` and the
  license/source-offer files.
- The installed `tools\rqbit.exe` SHA256 is
  `9FB0C0DBE63EA7CA04611039E0244E570D115E79D3A0D4AC2BBA22B9D80F3CBC`,
  matching the pinned GitHub release digest.
- The installed EXE was launched without `NOVA_RQBIT`; it found the bundled
  `tools\rqbit.exe`, streamed a magnet from a local peer, and killed its rqbit
  child when the window closed. The session stored the magnet, not the loopback
  stream URL.
- Silent uninstall succeeded (exit 0): the install directory was removed and
  `%APPDATA%\nova-player` settings were preserved.
- The default `tools\test-installer.ps1` smoke test passed on 2026-11-30: 42
  files, all bundled tool executables, x64 GUI PE subsystem 2, the pinned rqbit
  hash, unchanged `.m3u`/`.m3u8` registry values, preserved settings and complete
  uninstall. The opt-in association and GUI launch paths were not run.
- Not verified: per-machine/admin install, file-association/default-app
  dialogs, context-menu behavior, reboot/upgrade paths and SmartScreen/signing.
  Those require a disposable VM or human confirmation.

## Vendor tools and cache

`tools/fetch-vendor-tools.ps1` resolves current upstream releases and records
exact versions, archive URLs, SHA256 hashes, installed file hashes, licenses and
source URLs in `vendor/tools-manifest.json`.

| Tool | Official source | Verification |
| --- | --- | --- |
| FFmpeg / ffprobe | Gyan `ffmpeg-release-full.7z` | Gyan `.ver` and `.sha256`, plus matching Gyan release metadata |
| mpv x64 | shinchiro/mpv-winbuild-cmake latest non-prerelease asset | GitHub release asset SHA256 digest and x64 PE check |
| yt-dlp.exe | yt-dlp latest release | Official `SHA2-256SUMS`, GitHub asset digest and x64 PE check |
| rqbit.exe | rqbit latest release | GitHub release asset SHA256 digest and x64 PE check |
| 7zr build extractor | 7-Zip latest `7zr.exe` | GitHub release asset SHA256 digest |

Gyan currently has no release-full ZIP, so the script uses its smaller official
7z archive. mpv also publishes 7z archives. A verified standalone 7zr is cached
for build-time extraction. It is not installed or bundled. No FFmpeg, mpv, yt-dlp or
rqbit binary is executed during staging.

Validated on 2026-11-28/29:

| Tool | Version | Archive bytes | Archive SHA256 |
| --- | --- | --- | --- |
| FFmpeg | `9.1` | 75,452,955 | `1a86f2c8b51b4990ae9a0b0f8bd4f345f5c79389d293ac3fda128a58ec507b16` |
| mpv | `20261111-bcde6b93cc` | 34,181,485 | `f259b5fd4b5c395617c948a4fadcdf55bba1c5282fb7c13e88626b3f71072baf` |
| yt-dlp | `2026.11.23` | 23,627,865 | `622ed48023cac1daa52a3bf3a6ac38f03514de214b5f0fa069389fd0f6d17e5c` |
| rqbit | `9.1.0` | 12,760,064 | `9fb0c0dbe63ea7ca04611039e0244e570d115e79d3a0d4ac2bba22b9d80f3cbc` |

The installed payload above is 638,306,289 bytes across 42 files, including
the four runtime tools, their licenses and the handover document. These are snapshot measurements,
not promises about future "latest" releases; re-run the installer workflow
and publish fresh hashes/counts for each release.

A valid cache is reused without network access. To resolve upstream again and
download only changed archives:

```powershell
pwsh -NoProfile -ExecutionPolicy Bypass -File tools\fetch-vendor-tools.ps1 -RefreshVendor
```

Use another cache location, including a pre-populated offline cache:

```powershell
pwsh -NoProfile -ExecutionPolicy Bypass -File tools\fetch-vendor-tools.ps1 -VendorDir D:\nova-vendor-cache
pwsh -NoProfile -ExecutionPolicy Bypass -File tools\build-installer.ps1 -VendorDir D:\nova-vendor-cache
```

`vendor/` is ignored by Git. No third-party binary belongs in the source repo.
If a download, checksum, version, archive layout or x64 PE check fails, staging
stops. It never substitutes a stale or unverified file.

"Latest" is resolved at fetch time, not pinned in source. Two builds on different
days can produce different installers. For a reproducible release, preserve the
entire verified `vendor/` cache and `tools-manifest.json`, then rebuild with that
`-VendorDir` without `-RefreshVendor`. Review upstream changes before publishing.

## Install

Run `dist\NovaPlayer-Setup-<version>.exe`. Setup offers per-user and per-machine
installation. Per-user is the default and does not require elevation.
Per-machine requires administrator approval through UAC.

| Scope | Default install folder | Shortcut locations | Association registry |
| --- | --- | --- | --- |
| Current user | `%LOCALAPPDATA%\Programs\Nova Player` | User Start Menu and, if selected, user desktop | `HKCU\Software\Classes`, `HKCU\Software\NovaPlayer`, `HKCU\Software\RegisteredApplications` |
| All users | `%ProgramFiles%\Nova Player` | Common Start Menu and, if selected, common desktop | `HKLM\Software\Classes`, `HKLM\Software\NovaPlayer`, `HKLM\Software\RegisteredApplications` |

The `HKA` registry root follows the selected scope. A per-machine install does
not prevent a later per-user install, but both use the same stable application
ID and install under different directories. Uninstall the copy you intend to
remove.

The main application component is required. Tasks are:

| Task | Internal name | Default |
| --- | --- | --- |
| Start Menu shortcut | `startmenu` | Selected |
| Desktop shortcut | `desktopicon` | Not selected |
| Associate media files with Nova Player | `associate` | Not selected |
| Add "Play with Nova Player" to supported files | `contextmenu` | Not selected |
| Run Nova Player at sign-in | `startup` | Not selected |
| Install bundled playback tools | `bundledtools` | Selected |

The `startup` task writes only the per-user
`HKCU\Software\Microsoft\Windows\CurrentVersion\Run\NovaPlayer` value, even for
an all-users install. It adds no admin requirement and is removed on uninstall.

Setup remembers task choices from an earlier install of the same application.
Command-line callers can select an exact task list:

```powershell
.\dist\NovaPlayer-Setup-0.1.0.exe /CURRENTUSER /TASKS="startmenu,bundledtools"
.\dist\NovaPlayer-Setup-0.1.0.exe /ALLUSERS /TASKS="startmenu,desktopicon,associate,contextmenu,startup,bundledtools"
```

`/ALLUSERS` still requires elevation. There is no UAC bypass. Setup adds no
services, scheduled tasks or persistent PATH entries.

## Bundled tools and licenses

The `bundledtools` task installs:

```text
tools\ffmpeg.exe
tools\ffprobe.exe
tools\mpv.exe
tools\mpv.com
tools\*.dll
tools\yt-dlp.exe
tools\rqbit.exe
licenses\FFmpeg-*.txt
licenses\mpv-*.txt
licenses\yt-dlp-*.txt
licenses\rqbit-LICENSE.txt
licenses\tools-manifest.json
licenses\SOURCE-OFFER.txt
```

mpv's required DLLs and any runtime `shaders` or `fonts` directories come from
the official archive. FFmpeg's `ffplay.exe`, mpv documentation and locales are
not included. Nova's own MIT license remains in the install root.

At startup, Nova prepends its `tools\` folder to its own process `PATH` once,
before settings and playback initialization. Child FFmpeg, mpv, yt-dlp and rqbit
processes inherit it. The mpv, yt-dlp and rqbit discovery functions also check
`tools\` directly. This does not modify machine or user PATH, and explicit
`NOVA_MPV`, `NOVA_YTDLP`, `NOVA_RQBIT` or Settings paths still take priority.

The finish page and Add/Remove Programs comments show the exact bundled
versions. The finish page points to `licenses\`. FFmpeg and mpv are GPL;
yt-dlp is Unlicense, with additional PyInstaller component licenses; rqbit is
Apache-2.0. Nova's MIT license does not relicense them or make the complete
installer MIT-licensed.

### Distribution warning

Bundling GPL/LGPL/Apache binaries creates source-availability and distribution
obligations. `SOURCE-OFFER.txt` records exact upstream source and binary URLs,
but the distributor must verify source availability for FFmpeg, mpv, rqbit and every
bundled dependency. A URL list alone may not satisfy every written-offer or
corresponding-source requirement. Obtain counsel review before publishing.

## File associations and the context menu

The `associate` task registers three program IDs:

- `NovaPlayer.Video` for video extensions.
- `NovaPlayer.Audio` for audio extensions.
- `NovaPlayer.Playlist` for `.m3u` and `.m3u8` playlists, distinct from both.

Each program ID has an icon, a friendly type name and an open command that passes
the selected file as `"%1"`. Setup also:

- Adds the matching program ID to `OpenWithProgids` for every extension below.
- Registers `Software\NovaPlayer\Capabilities` and its `FileAssociations` values.
- Adds Nova Player to `RegisteredApplications` so Windows can list it in Default
  apps.
- Registers the `nova://` URL protocol with a quoted `"%1"` command, matching the
  argv shape the app parses at startup.

The list matches `MEDIA_EXTS` in `src/player.rs`:

| Type | Extensions |
| --- | --- |
| Video | `.3gp`, `.asf`, `.avi`, `.divx`, `.f4v`, `.flv`, `.gif`, `.mkv`, `.m2ts`, `.m4v`, `.mov`, `.mp4`, `.mpeg`, `.mpg`, `.mts`, `.mxf`, `.nut`, `.ogv`, `.rm`, `.rmvb`, `.ts`, `.vob`, `.webm`, `.wmv` |
| Audio | `.aac`, `.aif`, `.aiff`, `.amr`, `.ape`, `.au`, `.ac3`, `.dts`, `.flac`, `.m4a`, `.mka`, `.mp3`, `.oga`, `.ogg`, `.opus`, `.tta`, `.wav`, `.wma`, `.wv` |
| Playlist | `.m3u`, `.m3u8` |

The `contextmenu` task adds **Play with Nova Player** under each listed
extension's `SystemFileAssociations` key. It can be selected independently of
`associate`. Unsupported extensions do not receive a Nova context-menu entry.

### Windows 10/11 default-app behavior

Selecting `associate` does not replace an existing default application. It makes
Nova available in **Open with** and in **Settings > Apps > Default apps**. Windows
10 and 11 may require the user to confirm Nova for each file type in that Settings
page. Windows protects the resulting default choice, commonly called
`UserChoice`, and installers must not overwrite it silently.

If you want Nova to open a type by default, open **Settings > Apps > Default
apps**, choose the extension and select Nova Player. The Setup finish page repeats
this caveat when the association task is selected.

Uninstall removes Nova's `OpenWithProgids` values, program IDs, capabilities,
RegisteredApplications value, `nova://` protocol key and context-menu keys. It
also removes the optional startup Run value without touching other Run entries.
It does not change another application's default handler or edit Windows
`UserChoice` records. If Nova was a default, check Default apps afterward.

## Runtime dependencies

With `bundledtools` selected, no runtime dependency download is needed. If the
task is cleared, Nova can use external tools found through `NOVA_MPV`,
`NOVA_YTDLP`, `NOVA_RQBIT`, Settings, the install folder or `PATH`.

| Tool | Needed for | External installation |
| --- | --- | --- |
| `ffmpeg.exe` and `ffprobe.exe` | Native playback and metadata probing | `winget install --id Gyan.FFmpeg` |
| `mpv.exe` | Optional mpv backend | `winget install --id shinchiro.mpv`, or set `NOVA_MPV` / Settings > Backend |
| `yt-dlp.exe` | Optional URL resolution (GPUI prompt not ported) | `winget install --id yt-dlp`, or set `NOVA_YTDLP` / Settings > Backend |
| `rqbit.exe` | Magnet-link streaming | Download the official rqbit release, or set `NOVA_RQBIT` |

Local files and M3U playlists can play without mpv, yt-dlp or rqbit, but the
native backend needs FFmpeg and ffprobe. Close and reopen Nova after changing an external `PATH` so it
inherits the new environment.

## Update and uninstall

Run a newer Setup over the existing install. Setup uses Restart Manager through
`CloseApplications=yes` to detect running Nova, FFmpeg, mpv, yt-dlp or rqbit processes,
asks before closing them, and replaces files only after the executables are no
longer locked.

Uninstall from **Settings > Apps > Installed apps**, or run the generated
`unins000.exe` in the install folder. The uninstaller has the Nova name, version
and icon. It removes installed files, bundled tools, licenses and owned
shortcuts/registry entries. It does not remove unrelated files a user added to
the install folder.

Settings and logs stay in `%APPDATA%\nova-player` and are preserved by default.
Delete that folder manually only if you also want to remove settings, resume
positions and logs. Per-machine uninstall affects machine-wide files and registry
entries; it does not delete any user's roaming settings.

Setup has no `-Uninstall` switch. The portable helper has a separate uninstall
path:

```powershell
pwsh -NoProfile -ExecutionPolicy Bypass -File tools\install-portable.ps1 -Uninstall -WhatIf
pwsh -NoProfile -ExecutionPolicy Bypass -File tools\install-portable.ps1 -Uninstall
```

Add `-RemoveSettings` to the portable command only if you want to delete
`%APPDATA%\nova-player` too. See [INSTALL.md](INSTALL.md) for the portable
workflow.

## Portable data mode (model only)

`src/portable_mode.rs` can root mutable state under `<exe dir>/data` when a
`nova-portable.ini` or `portable` marker sits beside the executable, or when
`--portable-data <dir>` or `NOVA_PORTABLE_DATA` is supplied. The module only
resolves paths; only the standalone health-check service consumes them.
Settings, the SQLite
library, cache and logs still use `%APPDATA%\nova-player`, so the portable
archive is not yet self-contained. The portable ZIP and its helper
install/uninstall flow are unchanged.

## Installer smoke test

Run the reusable per-user install/uninstall check against a built Setup:

```powershell
pwsh -NoProfile -ExecutionPolicy Bypass -File tools\test-installer.ps1 -Setup .\dist\NovaPlayer-Setup-0.2.0.exe -ExpectedVersion 0.2.0
```

`-Setup` is mandatory and `-ExpectedVersion` is optional. The expected version
must be numeric. The script checks it against the Setup and uninstall registry
metadata, and against the installed app when version metadata is embedded.

The default run selects exactly `/TASKS=bundledtools`. It prints the Setup
SHA256, requires exit 0, accepts 38-50 installed files around the v0.2.0 count
of 42, checks FFmpeg/ffprobe, mpv, yt-dlp and rqbit, verifies the app is an x64
GUI PE, and compares rqbit with the pinned v0.2.0 SHA256 recorded above. Update
`$script:PinnedRqbitSha256` when a release intentionally ships a different
verified rqbit binary.

Nova Player has no `--help` mode. Passing `--help` would open the GUI, so the
script never uses it. Add `-Launch` only when a display check is wanted. It
requires `DISPLAY2`, moves the window there, waits for a `Nova Player` title,
and closes only the process it started. The launched app uses isolated
`APPDATA` and `LOCALAPPDATA` directories under the test temp folder.

Association writes are also opt-in:

```powershell
pwsh -NoProfile -ExecutionPolicy Bypass -File tools\test-installer.ps1 -Setup .\dist\NovaPlayer-Setup-0.2.0.exe -ExpectedVersion 0.2.0 -Associate
pwsh -NoProfile -ExecutionPolicy Bypass -File tools\test-installer.ps1 -Setup .\dist\NovaPlayer-Setup-0.2.0.exe -ExpectedVersion 0.2.0 -Associate -Startup
```

Without `-Associate`, the test snapshots the `.m3u` and `.m3u8` playlist
registrations, the `nova://` command and the startup Run value, then requires
them to remain unchanged. With `-Associate`, it selects `bundledtools,associate`
and verifies the `NovaPlayer.Playlist` `OpenWithProgids` and capability values
(not `NovaPlayer.Video`), the playlist open command and the quoted `nova://`
command; the uninstaller must remove them. `-Startup` adds `startup` to the task
list, verifies the quoted per-user Run value and requires its removal. Both
modes write real HKCU registrations and refuse to run if Nova is already
registered.

The test refuses to start while Nova Player is running or while a Nova Player
installation is registered. It backs up `%APPDATA%\nova-player`, verifies that
uninstall preserves it, and restores the backup if the installer changes it.
It runs `unins000.exe`, checks removal of
the install directory and uninstall entry, and removes its temp folder on
success and failure. No test artifacts are written to the repository.

## Signing and limitations

The Setup and application executable are unsigned. SmartScreen or Defender may
show a warning on first run. Verify the SHA256 printed by the build or supplied
by the publisher before running a downloaded copy. Code signing, dependency pinning in source are not implemented. Update-check and
background download services (`update_check`, `update_install`,
`update_notification`, `updater_service`) are merged as standalone modules but
not connected to the app shell, so the installer does not apply automatic
updates; each new version is a manual Setup or portable replacement.

The installer supports x64-compatible Windows only. Numeric `-Version` overrides
must match the release being packaged. Default-app selection remains a Windows
Settings workflow and cannot be made invisible to the user. "Latest" vendor
resolution makes builds time-dependent unless the verified cache is preserved.

## Testing checklist

Static and headless checks:

- Parse `tools\fetch-vendor-tools.ps1`, `tools\build-installer.ps1` and
  `tools\test-installer.ps1` with Windows PowerShell 5.1 and PowerShell 7.
- Verify official archive hashes, yt-dlp `SHA2-256SUMS`, x64 PE headers, required
  files and the generated manifest.
- Re-run the fetch script against the cache and confirm it makes no network
  requests. Test `-VendorDir` with a copied offline cache.
- Compare all three installer extension sets against `MEDIA_EXTS`: OpenWithProgids,
  Capabilities and context-menu keys; confirm `.m3u`/`.m3u8` use
  `NovaPlayer.Playlist` in the first two.
- Run `cargo test --test runtime_tools` with dummy files and PATH. It must not
  open a window or execute a media tool.
- Review every registry entry for the correct `Tasks` value and uninstall flag.
- Compile with Inno Setup 6.3 or newer on the release builder. Do not treat a
  successful script review as an ISCC compile.

Manual checks on disposable Windows 10 and 11 accounts or VMs:

- Per-user install as a standard user, with no elevation prompt.
- Per-machine install as administrator, with correct common shortcuts and HKLM
  registrations.
- Bundled tools install by default, launch from `tools\`, and do not alter the
  persistent PATH.
- Clearing `bundledtools` omits tools and licenses and leaves external discovery
  available.
- Default task selection leaves associations and the context menu untouched.
- `associate` adds all 45 extensions (24 video, 19 audio, 2 playlist) without
  changing a pre-existing default.
- `.m3u`/`.m3u8` use `NovaPlayer.Playlist`, and a `nova://open?url=...` link opens
  in Nova with a quoted `"%1"` command.
- `startup` adds a per-user Run value; uninstall removes it and leaves other Run
  entries intact.
- Nova appears in Default apps, and the user can select it through Windows
  Settings.
- `contextmenu` appears for a supported extension and not for an unsupported one.
- Opening from **Open with**, the context menu and a double-click after setting a
  default passes filenames and install paths containing spaces correctly.
- Finish-page notes show exact tool versions and the license folder.
- Updating and uninstalling while Nova or a bundled tool is running does not
  leave a locked EXE.
- Uninstall removes bundled files and Nova's owned registry values but keeps
  another application's defaults and `%APPDATA%\nova-player`.
- Portable `-Uninstall` remains separate from Setup uninstall and preserves
  settings unless `-RemoveSettings` is passed.

# Install on Windows

Nova Player has two distribution paths:

- **Setup** installs per-user or per-machine, creates shortcuts, can register
  media associations and can bundle FFmpeg, mpv, yt-dlp and rqbit. Build and behavior
  are documented in [INSTALLER.md](INSTALLER.md).
- **Portable** uses an **unsigned zip**. Nothing needs administrator rights:
  unzip it and run `nova-player.exe`, or use `tools\install-portable.ps1` for a
  repeatable per-user install with shortcuts. The portable archive does not
  bundle runtime tools.

The portable script makes no network calls, writes no registry keys by default,
and never touches media files or `%APPDATA%\nova-player` except on an explicit
uninstall with `-RemoveSettings`.

## What the portable release contains

`tools\build.ps1` stages `dist\NovaPlayer-<version>\` and zips it to
`dist\NovaPlayer-<version>.zip`. The archive is flat and contains:

```
nova-player.exe
README.md
LICENSE.txt          # full MIT license + third-party notice
NOTICE               # portable vs Setup bundling and license boundaries
THIRD-PARTY.md
assets\              # icon sources (make_icon.ps1, nova.ico, nova.png, nova.rgba)
docs\                # INSTALL.md, INSTALLER.md, BRAND.md, DESIGN.md, THIRD-PARTY.md, YOUTUBE.md
```

The build script prints the SHA256 of both the zip and `nova-player.exe`. The
zip does **not** contain a checksum file, so keep that output if you want to
verify a download. `-ExpectedHash` below takes the **EXE** hash, not the zip
hash. See [README.md](../README.md) for build instructions and
[THIRD-PARTY.md](THIRD-PARTY.md) for license caveats.

## Manual install

1. Unzip `NovaPlayer-<version>.zip` anywhere under your user profile, for
   example `%LOCALAPPDATA%\Programs\NovaPlayer`.
2. Run `nova-player.exe` from that folder. There is no setup step and no
   registry entry.

Pass file paths, folders, `.m3u`/`.m3u8` playlists or a `magnet:` link on the
command line. In the app, **Open** selects a file or M3U playlist and **Torrent**
opens the magnet link currently on the clipboard. The GPUI build has no drag and
drop or yt-dlp URL prompt yet.

## Scripted install

Works in Windows PowerShell 5.1 and PowerShell 7. Preview first:

```powershell
pwsh -NoProfile -ExecutionPolicy Bypass -File tools\install-portable.ps1 -WhatIf
```

If the preview is right, run it without `-WhatIf`:

```powershell
pwsh -NoProfile -ExecutionPolicy Bypass -File tools\install-portable.ps1
```

The script:

- finds the newest `dist\NovaPlayer-*\` folder, or the newest
  `dist\NovaPlayer-*.zip`, unless `-Source` points at a folder, zip, or
  `nova-player.exe`;
- computes the EXE SHA256 and size, checks `-ExpectedHash` / `-ExpectedSize`
  when supplied, and verifies the copy after installing;
- copies the release files above to `%LOCALAPPDATA%\Programs\NovaPlayer`,
  moving any existing install to a sibling `NovaPlayer.backup-<timestamp>`
  folder first (old backups are left in place);
- writes `.nova-install.json` in the install folder so uninstall can recognise
  its own files;
- creates a per-user Start Menu shortcut with `WScript.Shell`, and a desktop
  shortcut only with `-DesktopShortcut`;
- reports which of `ffmpeg.exe`, `ffprobe.exe`, `mpv.exe`, `yt-dlp.exe` and
  `rqbit.exe` were found, with install hints for the missing ones;
- makes **no registry writes** unless `-RegisterUninstall` is passed. That
  switch adds a per-user `HKCU\Software\Microsoft\Windows\CurrentVersion\
  Uninstall\NovaPlayer` entry (no admin) whose Uninstall command re-runs this
  script with `-Uninstall -Force`.

Options:

| Option | Effect |
| --- | --- |
| `-Source <path>` | Folder, `.zip`, or `nova-player.exe` to install from. |
| `-ExpectedHash <sha256>` | Reject the source unless the **EXE** SHA256 matches; the hash printed by `tools\build.ps1` on the `EXE` line. |
| `-ExpectedSize <bytes>` | Reject the source unless the EXE size matches. |
| `-DesktopShortcut` | Also create `Desktop\Nova Player.lnk`. |
| `-NoShortcut` | Skip both shortcuts (wins over `-DesktopShortcut`). |
| `-RegisterUninstall` | Opt in to the per-user HKCU uninstall entry. |
| `-Force` | Replace an existing install/shortcut without the usual prompts; still keeps a backup. |
| `-WhatIf` / `-DryRun` | Print every planned action and change nothing. |

Example with a verified download and a desktop icon:

```powershell
pwsh -NoProfile -ExecutionPolicy Bypass -File tools\install-portable.ps1 `
  -Source .\dist\NovaPlayer-0.1.0.zip `
  -ExpectedHash CC2FEDAA03DA084B1E7918749F9AB72DA976A8367C31B06A704D7B904E1D87EE `
  -ExpectedSize 15044096 -DesktopShortcut -RegisterUninstall
```

Hashes are release-specific; take current values from your own `tools\build.ps1`
run rather than copying the example above.

## Paths

| Purpose | Path |
| --- | --- |
| Installed files | `%LOCALAPPDATA%\Programs\NovaPlayer\` |
| EXE | `%LOCALAPPDATA%\Programs\NovaPlayer\nova-player.exe` |
| Install marker | `%LOCALAPPDATA%\Programs\NovaPlayer\.nova-install.json` |
| Previous install backup | `%LOCALAPPDATA%\Programs\NovaPlayer.backup-<timestamp>\` |
| Start Menu shortcut | `%APPDATA%\Microsoft\Windows\Start Menu\Programs\Nova Player.lnk` (or the redirected Programs folder) |
| Desktop shortcut | `%USERPROFILE%\Desktop\Nova Player.lnk` (only with `-DesktopShortcut`) |
| Settings | `%APPDATA%\nova-player\settings.json` |
| Log | `%APPDATA%\nova-player\nova.log` |

Settings and logs are written by the app on first run and survive every install
and uninstall unless you explicitly delete them.

## Optional dependencies

None are bundled by the portable build or install script. The Windows Setup can
bundle verified copies under `tools\`; see [INSTALLER.md](INSTALLER.md). Both
paths report missing tools, and neither downloads anything during installation.

| Tool | Needed for | If missing |
| --- | --- | --- |
| `ffmpeg.exe` + `ffprobe.exe` | Native playback backend, metadata probing, smoke tests | `winget install --id Gyan.FFmpeg` |
| `mpv.exe` | Optional mpv backend (hardware decoding, sidecar subtitles); Auto falls back to native | `winget install --id shinchiro.mpv`, or set `NOVA_MPV` / Settings -> Backend |
| `yt-dlp.exe` | Optional URL resolution (Rust core; GPUI prompt not ported) | `winget install --id yt-dlp`, or set `NOVA_YTDLP` / Settings -> Backend |
| `rqbit.exe` | Magnet-link streaming and the **Torrent** button | Download the official `rqbit.exe`, put it in `tools\`, or set `NOVA_RQBIT` |

Local files, M3U playlists and subtitles work without mpv, yt-dlp and rqbit.
Nova auto-detects `mpv.exe` and `yt-dlp.exe` next to the EXE, in `tools\`, on
`PATH`, and in common Program Files / LocalAppData locations; see
[YOUTUBE.md](YOUTUBE.md) for the yt-dlp search order. `rqbit.exe` is found via
`NOVA_RQBIT`, `tools\`, the EXE folder or `PATH`. After installing a tool, close
and reopen Nova Player so it inherits the updated `PATH`.

## Updating

Run `tools\build.ps1` again, then re-run the install script with the new source
(and its new `-ExpectedHash`). The script moves the old install to a timestamped
backup before copying; settings in `%APPDATA%\nova-player` are untouched. For a
manual update, close Nova Player, unpack the new archive over the old folder,
and keep `%APPDATA%\nova-player`.

Setup updates use `NovaPlayer-Setup-<version>.exe` instead. Setup and portable
installs use different default folders and uninstallers. See
[INSTALLER.md](INSTALLER.md#update-and-uninstall).

## Portable uninstalling

```powershell
pwsh -NoProfile -ExecutionPolicy Bypass -File tools\install-portable.ps1 -Uninstall -WhatIf
pwsh -NoProfile -ExecutionPolicy Bypass -File tools\install-portable.ps1 -Uninstall
```

Without `-WhatIf` the script asks you to type `YES` (skip the prompt with
`-Force`). It deletes only the install directory that contains its
`.nova-install.json` marker, shortcuts that point into that directory, and — if
you registered one — the HKCU uninstall entry. It refuses to delete an unknown
directory that lacks the marker unless `-Force` is given.

Settings and logs are kept. To delete them too, add `-RemoveSettings`:

```powershell
pwsh -NoProfile -ExecutionPolicy Bypass -File tools\install-portable.ps1 -Uninstall -RemoveSettings
```

For Setup, use **Settings > Apps > Installed apps > Nova Player > Uninstall**,
or run `unins000.exe` from the install folder. Setup preserves
`%APPDATA%\nova-player` by default and removes its bundled tools and licenses.

Manual portable uninstall: close Nova Player, delete
`%LOCALAPPDATA%\Programs\NovaPlayer`, both `Nova Player.lnk` shortcuts, and (if
you no longer need them) `%APPDATA%\nova-player`.

## Windows 10/11 and SmartScreen

- Windows 10 x64 and Windows 11 x64 are supported. Mica requires Windows 11
  22H2+; on Windows 10 the app uses the dark fallback theme.
- The portable archive, application EXE and Setup are **unsigned**, so
  SmartScreen/Defender may warn on first run and Windows may show "more info"
  before allowing launch. Verify the SHA256 against your own
  `tools\build.ps1` or `tools\build-installer.ps1` output before trusting a
  downloaded copy. Code signing, MSIX and auto-update are not implemented.
- Running the helper scripts may require `-ExecutionPolicy Bypass` on a machine
  whose policy blocks local scripts; this changes only that one process.
- If a shortcut is missing after install, check that the Start Menu / Desktop
  folder has not been redirected (known folder redirection); the script uses
  the Windows known-folder paths with `%APPDATA%` / `%USERPROFILE%` fallbacks.

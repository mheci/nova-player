# Security audit

## Scope and method

Snapshot reviewed on 2026-11-28 at 21:43 +02:00. This was a read-only static review of `src/`, tests, Cargo metadata, the bundled mpv manual, and the build/install scripts. I also inspected installed mpv/FFmpeg/yt-dlp file metadata and signatures. I did not launch Nova, mpv, FFmpeg, or yt-dlp, open a display, make media requests, run the installer, or change source files.

Threat model: one unelevated interactive Windows user. Relevant attackers include malicious media or URLs, a corrupted or untrusted settings file, a writable working directory or PATH entry, a substituted release archive, and another local process with access to the user's files. Same-user attacks are called out because they are not a privilege boundary on a normal `%APPDATA%` directory.

Source files changed in other workstreams during this review. Line numbers below match the final reads at the snapshot time.

## Summary

No Critical issue was verified. The two High findings turn configuration data into code execution. The most important Medium findings expose credentials or allow lost settings/resume data.

1. Disable yt-dlp configuration and plugin loading for Nova-owned invocations.
2. Replace the mpv option denylist with a safe allowlist.
3. Canonicalize and trust external executable paths before launching them.
4. Keep cookies, signed URLs, and remote resume keys out of persistent files and logs.

## Critical

None verified.

## High

### 1. yt-dlp loads executable configuration from the working directory and portable/user config paths

**Status:** Verified invocation gap and verified upstream yt-dlp behavior. Not executed during this audit.

**Files:** `src/ytdlp.rs:1477-1500`, `src/ytdlp.rs:939-977`, `src/app.rs:263-285`

Nova starts yt-dlp with argument arrays but does not pass `--ignore-config` or `--no-plugin-dirs`. It also inherits the current working directory. Current yt-dlp loads `yt-dlp.conf` beside its executable, from the home/current directory, and from `%APPDATA%\yt-dlp`. Configuration accepts the same options as the command line, including plugin directories, external credential commands, aliases, proxies, and update channels. The mpv hook path likewise receives no fixed `ignore-config` option.

**Scenario:** A user runs Nova from an extracted or downloaded folder containing a crafted `yt-dlp.conf` and plugin files, then opens a stream URL. yt-dlp can load that configuration and execute plugin or command-capable behavior before Nova validates the returned metadata. A crafted portable yt-dlp installation has the same problem.

**Impact:** Arbitrary code execution as the user, with access to browser-cookie options, proxy settings, and other credentials available to the process.

**Minimal fix:** Put fixed `--ignore-config` and `--no-plugin-dirs` arguments before any caller-supplied arguments. Set the child working directory to a trusted application/tool directory. For mpv, append `ignore-config=` and `no-plugin-dirs=` through `--ytdl-raw-options-append` after user options. Disable JavaScript runtimes or remote components as well if the supported sites do not require them.

### 2. The mpv option table permits script execution, config loading, and destructive file writes

**Status:** Verified. mpv behavior is documented in `mpv-options.rst`; no live mpv process was started.

**Files:** `src/mpv.rs:25-46`, `src/mpv.rs:121-129`, `src/settings.rs:64-65`, `src/settings.rs:579-640`, `mpv-options.rst:813-822`, `mpv-options.rst:835-839`, `mpv-options.rst:872-895`, `mpv-options.rst:936-942`

`RESERVED` is an exact-name denylist. It omits `script`, `scripts`, `include`, `use-filedir-conf`, `load-scripts`, `profile`, `log-file`, `dump-stats`, `playlist`, and `load-unsafe-playlists`. These values are appended after Nova's trusted arguments. mpv's `--no-config` does not block explicitly requested `--include` files, and its manual calls `--use-filedir-conf` dangerous for untrusted media. `--log-file` truncates an existing file.

**Scenario:** A valid but untrusted `settings.json` sets `mpv.script` or `mpv.include` to an attacker-controlled Lua/JS/config file. The next mpv launch executes it. A `log-file` value can instead destroy an existing user file. If a user enabled `use-filedir-conf`, a crafted media directory can supply the config.

**Impact:** Arbitrary code execution as the user, loading untrusted configuration despite `--no-config`, and arbitrary file truncation within the user's permissions.

**Minimal fix:** Use an allowlist of non-code, non-file-output options for embedded mode. At minimum reserve all script/config/profile/playlist loaders and file-writing options, reject unknown keys from persisted JSON, and append enforced embedding arguments after user options.

## Medium

### 3. External executable discovery trusts relative and user-writable search locations

**Status:** Verified code and search-order gap. Exploitation requires a writable search location.

**Files:** `src/ytdlp.rs:581-617`, `src/probe.rs:593-606`, `src/mpv.rs:312-344`

yt-dlp checks every PATH entry before `%LOCALAPPDATA%` and Program Files. Empty or relative PATH entries become relative candidates, and `NOVA_YTDLP` is also accepted without canonicalization. ffprobe falls back to the bare name `ffprobe` when an adjacent FFmpeg/ffprobe pair is not found. Discovery checks only that a file exists and is not named `.bat`/`.cmd`; it does not verify a publisher, hash, or expected version.

**Scenario:** A planted `yt-dlp.exe` or `ffprobe.exe` wins through a user-writable or empty PATH entry. Nova launches it with the user's privileges. The yt-dlp path may also receive `--cookies-from-browser`.

**Impact:** Local code execution and supply-chain compromise of metadata extraction or native playback.

**Minimal fix:** Resolve candidates to absolute, non-UNC paths, reject empty/relative PATH entries, search trusted install directories before PATH, and verify an expected hash or Authenticode publisher before launch. Run a version check before enabling cookie access.

### 4. Secret HTTP headers and signed URLs are exposed in child process command lines

**Status:** Verified argument construction. Process-inspection access is platform/context dependent.

**Files:** `src/probe.rs:298-303`, `src/engine.rs:608-618`, `src/engine.rs:710-717`, `src/mpv.rs:130`

Native playback passes the complete `-headers` block, including `Cookie` and `Authorization` values, as an FFmpeg/ffprobe command-line argument. The full signed media URL is also an argument. mpv receives the full URL after `--`.

**Scenario:** A local process with process-inspection rights, crash reporting, or ETW access reads the child command line while protected media is open.

**Impact:** Disclosure of session cookies, authorization headers, and signed URL tokens to local observers.

**Minimal fix:** Route header-protected streams through mpv/yt-dlp so cookie values do not enter FFmpeg argv. Keep signed URLs out of logs and settings. If native playback must support secret headers, document the same-user command-line exposure or move secret transport to a protected pipe.

### 5. Remote URLs and signed tokens are persisted in resume settings

**Status:** Verified.

**Files:** `src/app.rs:566-580`, `src/playback.rs:64`

`save_resume` stores `p.path()` for every backend. Only the read path ignores HTTP(S) resume positions. Native playback therefore stores the resolved direct media URL, often containing query tokens, while mpv stores the original page URL.

**Scenario:** A user plays a URL for more than five seconds and quits. `%APPDATA%\nova-player\settings.json` now contains the full URL and token.

**Impact:** Persistent credential and browsing-history disclosure through settings backups, roaming/sync, diagnostics, or files accidentally shared with support.

**Minimal fix:** Return early from `save_resume` when `is_http_url(p.path())` is true. Resume persistence should be local-file only.

### 6. Concurrent Nova instances overwrite each other's settings and resume maps

**Status:** Verified.

**Files:** `src/settings.rs:170-203`, `src/app.rs:197-201`, `src/app.rs:566-580`

The save path replaces the whole JSON file without a lock or merge. Atomic rename prevents partial JSON, but it does not prevent lost updates.

**Scenario:** Two instances change volume or save different resume positions. The last rename replaces the earlier instance's complete settings snapshot.

**Impact:** Lost settings and resume data during ordinary multi-instance use.

**Minimal fix:** Enforce one application instance, or hold a named mutex and reload/merge the current file before the atomic replace. Resume keys need an explicit merge policy.

### 7. Track changes discard the outgoing track's resume position

**Status:** Verified.

**Files:** `src/app.rs:438`, `src/app.rs:566-580`, `src/app.rs:871-872`

`open_file` drops the old playback before saving its position. EOF auto-advance also opens the next track without calling `save_resume`. Resume is written only on explicit quit/close paths.

**Scenario:** Track A reaches EOF, or the user presses Next, then track B opens. A's current position is never persisted.

**Impact:** Resume loss for the common playlist workflow.

**Minimal fix:** Call `save_resume` before every playback replacement, including EOF advance, Next/Previous, opening a URL, and removing the current item.

### 8. Portable installation does not require an external trust anchor

**Status:** Verified.

**Files:** `tools/install-portable.ps1:337-344`, `tools/install-portable.ps1:395-420`, `tools/build.ps1:122-129`

`-ExpectedHash` is optional. Without it, the installer accepts the source's own hash, copies the EXE, verifies that the copy matches that same source, and creates shortcuts. The release archive and EXE are unsigned.

**Scenario:** A substituted ZIP or EXE is installed without `-ExpectedHash`. The post-copy check succeeds because it compares the malicious copy to the malicious source.

**Impact:** Persistent installation of an attacker-controlled executable.

**Minimal fix:** Require `-ExpectedHash` for ZIP and standalone-EXE sources, sign the release and installer, and fail closed when no trusted hash is available. Keep the existing post-copy verification.

## Low

### 9. Loopback/private URLs and UNC paths are accepted without a local-network policy

**Status:** Verified policy gap. SSRF/credential impact is user-assisted and environment dependent.

**Files:** `src/ytdlp.rs:476-503`, `src/probe.rs:160-190`, `src/app.rs:223-244`, `src/app.rs:785-809`

The URL validator allows localhost, private, and link-local addresses. Redirect targets are handled by yt-dlp/FFmpeg without Nova revalidation. Local UNC paths from dialogs, drag/drop, or command-line arguments are also passed to filesystem APIs and external tools.

**Scenario:** A crafted link directs yt-dlp/FFmpeg to a local admin service, or a user opens `\\attacker\share\video.mp4` and Windows attempts SMB authentication.

**Impact:** Internal service probing or denial of service, and possible NetNTLM exposure depending on Windows policy. This is a desktop user action, not a server-side SSRF boundary.

**Minimal fix:** Add an explicit opt-in for local-network and UNC playback. For untrusted URLs, block loopback/private/link-local targets and revalidate redirects and resolved media URLs.

### 10. Settings and log writes follow links and use predictable temporary names

**Status:** Verified file-open behavior. Exploitation requires write access to the settings directory or a redirected `APPDATA`.

**Files:** `src/settings.rs:114-118`, `src/settings.rs:177-201`, `src/diag.rs:44-52`, `src/diag.rs:95-108`

The settings temp name is `.tmp-<pid>-<sequence>` and is opened with `create(true).truncate(true)`, which follows an existing link/hardlink. The log is opened in append mode without reparse-point checks. If `APPDATA` is missing, settings fall back to `./nova-player/settings.json`.

**Scenario:** An attacker who can write the settings directory pre-creates the predictable temp name as a link to another user file, or redirects `APPDATA` to an attacker-controlled directory.

**Impact:** File corruption or settings injection within the user's permissions. A normal per-user `%APPDATA%` ACL does not support a cross-user claim.

**Minimal fix:** Use `create_new(true)` with a random temp name, reject reparse points and unexpected hardlink counts, set a user-only DACL, and fail instead of using the current directory when `APPDATA` is absent.

### 11. Structurally valid settings can cause a persistent startup panic

**Status:** Verified.

**Files:** `src/settings.rs:138-154`, `src/settings.rs:60`, `src/app.rs:885-890`

Deserialization performs no semantic range validation. A negative `osc_autohide_secs` reaches `Duration::from_secs_f32`, which panics for negative values.

**Scenario:** A corrupt or hand-edited settings file contains `"osc_autohide_secs": -1`.

**Impact:** The application can crash on every launch until the file is manually repaired.

**Minimal fix:** Validate and clamp all numeric settings immediately after deserialization. Preserve and report semantically invalid files instead of using them.

### 12. The Settings save button clears dirty state even when the write fails

**Status:** Verified.

**Files:** `src/settings.rs:125-130`, `src/settings.rs:528-531`

The button sets `st.dirty = false` and calls `save()`, which only logs errors. It does not surface failure to the user.

**Scenario:** The disk is full or the settings path is denied. The user believes the Save button succeeded.

**Impact:** Silent loss of settings changes.

**Minimal fix:** Call `try_save`, show the error in the existing UI, and clear dirty state only after success.

### 13. `NOVA_MPV_LOG` can truncate an arbitrary file

**Status:** Verified option behavior from the bundled mpv manual. Requires control of the launching environment.

**Files:** `src/mpv.rs:118-120`, `mpv-options.rst:835-839`

Nova passes `NOVA_MPV_LOG` directly as mpv's `--log-file`. mpv opens that path for writing and truncates an existing file.

**Scenario:** The variable points to `settings.json`, a document, or another existing user file.

**Impact:** Data loss on the next mpv launch.

**Minimal fix:** Restrict this debug override to a dedicated Nova log directory and a new `.log` file. Reject existing files, UNC paths, and paths outside that directory.

### 14. mpv IPC naming and input handling have local denial-of-service gaps

**Status:** Verified local gaps. Actual DACL and cross-user reachability were not runtime-tested.

**Files:** `src/mpv.rs:87-88`, `src/mpv.rs:140-157`, `src/mpv.rs:403-417`, `src/mpv.rs:511-517`

The pipe suffix is the process ID plus nanoseconds since the second, not OS randomness. The reader uses unbounded `read_line`. Commands have no request IDs or response deadline; a stalled writer is detected only after repeated dropped queue updates. If `Ipc::start` fails after mpv is spawned, the `?` return drops the `Child` without an explicit kill/reap guard.

**Scenario:** A same-user process attempts pipe squatting or feeds an oversized line; handle exhaustion triggers the clone failure path.

**Impact:** Local denial of service, memory growth, or an orphaned mpv process.

**Minimal fix:** Use an OS-random or collision-checked name, cap IPC line size, add a post-spawn cleanup guard, and track/join the reader during shutdown.

### 15. `extra_args` validation is syntactic, not a security allowlist

**Status:** Verified latent API risk. The shipped Settings/UI paths currently pass an empty vector.

**Files:** `src/ytdlp.rs:389-444`, `src/ytdlp.rs:1477-1500`, `src/ytdlp.rs:963-977`, `src/settings.rs:99-111`, `src/app.rs:152-170`

Validation limits count, length, controls, and option-name syntax, and blocks `format`. It still permits command-capable options such as `plugin-dirs`, `netrc-cmd`, `config-locations`, `update-to`, and `exec`.

**Scenario:** A library caller or future settings UI passes untrusted advanced arguments through the public `YtdlpConfig`/`UrlUiConfig` API.

**Impact:** Code execution, unexpected updates, file writes, or network behavior outside Nova's intended metadata flow.

**Minimal fix:** Allowlist only required network/metadata flags. Reject config, plugin, executable, update, output, and postprocessor options, and append fixed security flags last.

## Named pipe facts versus speculation

**Verified in Nova:** The pipe name is predictable in form, there is no application-level authentication, the client polls for 900 ms, requests are serialized JSON values, and the reader has no line cap (`src/mpv.rs:87-103`, `src/mpv.rs:348-517`).

**Verified in current upstream mpv source:** The Windows IPC server creates a security descriptor for the current user and integrity level, uses `PIPE_REJECT_REMOTE_CLIENTS`, and uses `FILE_FLAG_FIRST_PIPE_INSTANCE`. I found no `ImpersonateNamedPipeClient` call in that implementation. The installed host mpv reports `v0.42.0-3-g902818753`, but its pipe ACL was not inspected live.

**Speculation, not a finding:** Older or custom mpv builds may use a broader default named-pipe DACL. Windows' default descriptor grants Everyone/Anonymous read access, but this review did not verify write access, command execution, impersonation, or a privilege-boundary break for any deployed build. No Critical or High pipe issue is claimed.

## Existing mitigations

- No shell is used for yt-dlp, mpv, ffprobe, or FFmpeg. URLs are separate arguments, yt-dlp URLs follow `--`, mpv paths follow `--`, and FFmpeg inputs follow `-i`.
- URL input is limited to HTTP(S), rejects userinfo, controls, whitespace, and shell-like characters, and rejects `file://`. Clipboard paste uses the same validator. Native dialogs and drag/drop supply local paths only.
- yt-dlp calls have deadlines, bounded stdout/stderr capture, cancellation, exact format IDs, no-playlist handling, and header-name/value/control/size validation. Header values are redacted from `Debug` output.
- mpv starts with `--no-config`, disables terminal input/default bindings/OSC, reserves core embedding/control options, uses a bounded writer queue, and kills/reaps the child on shutdown.
- Settings use a sibling temp file, `sync_all`, and rename. Corrupt JSON is copied to a `.bad` backup before defaults are used.
- ffprobe/FFmpeg diagnostics and yt-dlp failure details redact URLs. Subtitle reads are capped at 20 MiB and parsed without executing markup.
- Cargo dependencies are pinned with checksums in `Cargo.lock`. The build script makes no network calls, and Nova has no auto-update or runtime downloader.
- The installer uses a random GUID temp directory, removes it in `finally`, allowlists copied top-level release items, verifies the copied EXE against the source, and checks shortcut targets before replacement.
- The app icon is embedded at compile time. Runtime fonts use fixed `C:\Windows\Fonts` paths. No bundled font or downloaded asset path was found.
- Nova has no runtime screenshot or package writer. `screenshot_dir` has no production caller. The installer is the only archive extraction path reviewed.

## Supply-chain notes

On the audit host, the resolved mpv, FFmpeg, ffprobe, and yt-dlp files all reported `NotSigned`. Nova performs no publisher or hash verification before executing them. `ffmpeg-sidecar` also has its default `download_ffmpeg` feature enabled in `Cargo.toml:16`, although Nova never calls its download API. Disabling default features would remove unused downloader/extraction code and dependencies; it is hardening, not a verified runtime vulnerability.

Nova does not call `SetDefaultDllDirectories` or otherwise configure a DLL search path. Its Rust code uses Windows/system DLLs and statically linked crates; external mpv/FFmpeg builds control their own dependent DLL loading. I did not verify a plantable Nova-loaded third-party DLL path, so no DLL-hijacking finding is claimed.

## Not checked

- No GUI, display, audio device, real playback, named-pipe DACL query, impersonation test, yt-dlp config execution, SSRF request, installer run, build, or test suite was run.
- External mpv/yt-dlp behavior is based on the bundled manual and current upstream source/docs, not a live exploit demonstration.
- No claim is made about vulnerabilities inside FFmpeg, mpv, yt-dlp, Windows, or Rust dependencies themselves.

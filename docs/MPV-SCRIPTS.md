# mpv Lua scripts in Nova

Nova can use the real mpv runtime for Lua scripts. The official Windows `mpv.exe` includes LuaJIT. Nova's native FFmpeg backend has no Lua engine and cannot run these scripts.

Nova's settings panel manages the script list, script options and key forwarding; the mpv launch path appends the validated arguments on every playback start.

Scripts execute arbitrary code with the privileges of the Nova process. Only enable scripts you trust. A script can read and change files, start processes, access the network, or control mpv. Nova does not sandbox Lua.

## Runtime and current scope

Use the mpv backend, not the native FFmpeg backend. Nova looks for `NOVA_MPV`, an `mpv.exe` beside Nova, `C:\Program Files\MPV Player\mpv.exe`, other standard install locations, and `mpv.exe` on `PATH`.

The real runtime provides mpv's Lua API, including properties, commands, events, timers, key bindings, the `mp.options` and `mp.utils` modules, and OSD calls. Compatibility is at the mpv API level. Nova's embedding still differs from upstream mpv's own window.

The app passes one `ScriptConfig` from settings to the mpv launch path on every open. Settings → **mpv Lua scripts** adds files, toggles each file, removes files and edits `script-opts`. When the native backend is selected the controls are disabled and a hint explains that Lua needs mpv; scripts are never loaded silently by the native engine.

The native backend cannot load `.lua` files, provide `mp.register_event`, evaluate `require("mp.options").read_options`, or honor `mp.add_key_binding`.

## Script discovery

`nova_player::mpv_scripts::ScriptConfig` stores:

- `files`: explicit Lua files, in user order.
- `directories`: explicit directories, in user order.
- `disabled_scripts`: canonical paths of disabled scripts.
- `script_options`: ordered key/value pairs for `require("mp.options").read_options`.

`discover_scripts()` checks explicit files first. It then scans each configured directory without recursion and sorts that directory's entries by path. Only names ending in `.lua`, case-insensitively, are considered. Duplicate paths keep their first position. Every discovered script starts enabled unless its canonical path is disabled.

The limits are:

- 64 scripts after deduplication.
- 2 MiB per script file.
- 64 script options.
- 128 bytes per option key and 2048 bytes per option value.
- 8192 bytes for the complete encoded `--script-opts=...` argument.

Discovery rejects URLs, UNC/network paths, non-files, wrong extensions, control characters in paths, symlinks, and junctions. A discovered link cannot escape its configured directory. Directories are never loaded unless the user explicitly adds them. Nova does not scan mpv's `scripts` directory, `input.conf`, `mpv.conf`, or `script-opts` directory, and it does not download scripts.

The backend must keep `--no-config`. mpv then does not auto-load the user's normal configuration directories. Paths such as `~~home/` may be empty, and scripts that depend on mpv config files must handle that. Explicit `--script=` arguments still load.

The size check happens during discovery. It is a resource limit, not a sandbox or a guarantee against a file changing before mpv opens it.

## Install and use a script

Install a real mpv build that includes Lua support. The standard Windows location is:

```text
C:\Program Files\MPV Player\mpv.exe
```

Save this example as an explicit file such as `C:\Users\you\Documents\NovaScripts\pause-on-load.lua`:

```lua
mp.register_event("file-loaded", function()
    mp.command("set pause yes")
    mp.msg.info("Nova script paused the loaded file")
end)
```

In Nova, open **Settings → mpv Lua scripts** (collapsed by default) and click **Add .lua file…**. The picker accepts local `.lua` files only; the stored path is absolute and canonical. Each row has an enable checkbox, a file name or `missing` / `invalid` state, and a remove button. Uncheck a row to disable it without removing it. A file that has since been deleted is shown as `missing`; remove it or restore the file before playing. Nova shows an error if the stored configuration would be rejected at launch, and playback fails closed rather than loading a partial list.

For an embedded mpv build or another Rust host, the same arguments are available directly:

```rust
use nova_player::mpv_scripts::{append_script_args, ScriptConfig};
use std::process::Command;

let mut scripts = ScriptConfig::default();
scripts.files.push(
    r"C:\Users\you\Documents\NovaScripts\pause-on-load.lua".into(),
);

let mut command = Command::new(r"C:\Program Files\MPV Player\mpv.exe");
command
    .arg("--no-config")
    .arg("--vo=null")
    .arg("--ao=null");
append_script_args(&mut command, &scripts)?;
command.arg("--").arg(r"C:\Media\video.mkv");
```

`build_launch_args()` returns one `--script=<absolute path>` argument for each enabled script, followed by at most one `--script-opts=` argument. Nova appends them after user mpv options and trusted URL arguments, and before `-- <media>`. `script` and `script-opts` are reserved option-table names, so an ordinary mpv option row cannot replace Nova's script list. For URL playback the yt-dlp hook path is merged into the same `--script-opts=` argument rather than emitted twice; the extra keys win over same-named user entries.

## Script options

A script supplies a table of defaults. `read_options` fills matching keys and uses the script name as the option prefix:

```lua
local options = { label = "default" }
require("mp.options").read_options(options, mp.get_script_name())
local label = options.label
```

The corresponding Rust value is:

```rust
use nova_player::mpv_scripts::{ScriptConfig, ScriptOption};

let mut scripts = ScriptConfig::default();
scripts.script_options.push(ScriptOption {
    key: "pause_on_load-label".into(),
    value: "My label".into(),
});
```

The builder emits comma-separated `key=value` pairs in configured order. Keys may contain ASCII letters, digits, `-`, `_`, and `.`. Empty keys, duplicate keys, control characters, and values over the limits are rejected. CR, LF, and NUL are therefore never passed.

mpv key/value suboptions do not use shell quoting. Values that need protection use mpv's documented fixed-length form `%<UTF-8 byte length>%<value>`. For example, a raw value `a,b` becomes `%3%a,b`. Empty values become `%0%`. The same form preserves leading quotes, brackets, percent signs, backslashes, and surrounding whitespace. Do not pre-escape values or add shell quotes.

The settings panel exposes these as compact key/value rows with **Add option** and a per-row remove button. Invalid keys, duplicate keys, control characters and over-long values are shown inline in the panel and rejected by `encode_script_options()` before launch. There is no raw command-line editor.

All scripts can access the shared option map. Prefix keys with the script name to avoid collisions. Treat option values as sensitive until proven otherwise.

## Key forwarding

`mpv_key_name()` maps native or egui logical key names to mpv IPC `keypress` names. It covers:

- Letters and digits.
- `F1` through `F12`.
- Arrow keys.
- Space, Enter, Escape, Tab, Backspace, and Delete.
- Home, End, Page Up, and Page Down.
- Printable ASCII punctuation.
- `Ctrl`, `Alt`, `Shift`, and `Meta` prefixes in a stable order.

For example:

```rust
use nova_player::mpv_scripts::{mpv_key_name, KeyModifiers};

let name = mpv_key_name(
    "p",
    KeyModifiers { ctrl: true, shift: true, ..Default::default() },
)?;
assert_eq!(name, "Ctrl+Shift+p");
```

Send the result as a structured IPC command:

```json
{"command":["keypress","Ctrl+Shift+p"]}
```

`KeyForwardingPolicy` is the UI gate. Its default has no active backend and no video focus, so it forwards nothing. The app must set `mpv_active` and `video_focused` explicitly. Set `video_focused` only while the video surface owns keyboard focus. Menus, text fields, settings, and other Nova controls must clear it.

Resolve conflicts in this order:

1. Nova handles its own shortcuts and controls first.
2. If Nova consumed the event, do not forward it.
3. If the mpv backend is inactive, forwarding is disabled, or video focus is false, do not forward it.
4. Otherwise map the key and send `keypress` to mpv.

`map_unconsumed_egui_event()` ignores key releases, repeats, and non-key events. mpv receives presses only. Unsupported keys return an error; the UI ignores that key rather than guessing.

In Nova this runs after `Settings → Forward unmatched keys to mpv scripts` is enabled. It is **off by default**: script bindings can conflict with Nova's own shortcuts (Space, arrows, `[ ] \`, `S`, `Q`, `F`, `PgUp/PgDn`, `Ctrl+O/U/,`, number keys and Esc in fullscreen/settings). Nova's shortcuts always win; only keys it did not claim are sent. Forwarding is suppressed while a text field has focus, a menu/popup is open, the URL modal, settings or playlist panel is open, the volume popup is open, or the active backend is not mpv. `MpvBackend::keypress()` uses the same bounded, non-blocking IPC queue as volume/seek, so a stalled mpv cannot freeze the UI.

mpv applies its own text-key normalization. In particular, Shift with digits or punctuation can produce a different text key, and keyboard layouts matter. This foundation maps logical names and modifiers but does not synthesize layout-specific shifted symbols. Verify layout-sensitive script bindings during UI integration.

## OSD and overlay behavior

`mp.set_osd_ass()` and the `osd-overlay` command target mpv's video overlay. With Nova's embedded mpv video output, that overlay belongs to the mpv video surface. It is not an egui overlay and does not automatically become a Nova window or dialog.

The headless proof checks that these APIs accept commands. It does not inspect pixels. Nova reserves a constant slim bottom band for its controls in windowed mpv mode so the topmost overlay never covers them; in fullscreen the controls auto-hide. Visual stacking, scaling, and interaction with Nova controls still need a desktop check.

Scripts that create their own windows or dialogs, rely on mpv's input window, or assume upstream mpv's OSC and console may not behave the same way under Nova. Nova owns the surrounding window and input routing. Scripts using only the mpv client API and video overlay have the best compatibility.

## Security and lifecycle

- Scripts come only from explicit user-selected local files or explicitly selected local directories.
- Discovery and argument construction use no shell, script URL, downloader, or network request.
- Loaded Lua code is not restricted. It can use its own network or process APIs.
- Paths become absolute before launch. Option values are encoded as data, not command text.
- mpv's JSON IPC pipe has no authentication or encryption. Use a unique local pipe name and do not expose it to untrusted local processes.
- Nova's existing mpv child shutdown must remain in place. Tests kill and reap mpv and ffmpeg on failure as well as success.
- Do not log raw script options. `redact_script_log()` replaces every nonempty configured option value before a log is shown or saved.
- Redaction covers configured option values only. A script can still print other secrets, and local paths may contain a user name.

## Headless compatibility proof

Run:

```powershell
cargo test --test mpv_scripts real_mpv_lua_api_matrix_runs_headless -- --nocapture
```

The test skips with a clear message when mpv or ffmpeg is missing. It creates a one-second, 64x48 video with ffmpeg and starts real mpv with:

```text
--vo=null --ao=null --no-config --idle=no --keep-open=no
--input-ipc-server=<unique pipe> --log-file=<temporary log>
```

It also disables mpv's terminal, OSC, and Windows console window. No display, window interaction, network stream, or high-bandwidth media is used.

Seven scripts write seven unique marker files:

| Script | API proved | Marker evidence |
| --- | --- | --- |
| `01_event.lua` | `mp.register_event("file-loaded")` | Event callback ran. |
| `02_commands.lua` | `mp.command` sets pause and volume | Readback is pause yes and volume 37. |
| `03_observer.lua` | `mp.observe_property("time-pos")` | Numeric property callback ran. |
| `04_key.lua` | `mp.add_key_binding("F9", ...)` and mpv's `keypress` command | The scripted `keypress F9` ran the binding. |
| `05_options.lua` | `require("mp.options").read_options` | Comma, backslash, quote, empty, and percent values survived encoding. |
| `06_utils_osd.lua` | `mp.utils` file access, `mp.set_osd_ass`, `osd-overlay` | Marker write and both OSD calls succeeded. |
| `99_broken.lua` | Lua error isolation | Marker was written, mpv logged the intentional error, playback continued, and mpv exited successfully. |

The installed mpv 0.42 runtime no longer exposes `mp.utils.write_file`. The marker helper uses it when available. On mpv 0.42 it falls back to Lua's `io.open` and verifies the file with `mp.utils.file_info`. This still proves real Lua file writes and the `mp.utils` module without shelling out. The OSD check uses the legacy `mp.set_osd_ass(res_x, res_y, data)` signature exposed by this runtime.

A second headless test proves the IPC round trip over a real named pipe:

```powershell
cargo test --test mpv_scripts real_mpv_ipc_keypress_reaches_a_script_binding -- --nocapture
```

It starts mpv with `--vo=null --ao=null --keep-open=yes`, binds `F9` in a Lua script, writes a `ready` marker on `file-loaded`, sends `{"command":["keypress","F9"]}` through the IPC pipe from a helper writer thread, and waits for the script's marker before sending `quit`. Synchronous writes on this Windows mpv build can block, so the writer is detached and the marker is the evidence. The test skips with a clear message when mpv or ffmpeg is missing.

The test checks that every marker exists and validates its contents, including that the scripted `keypress F9` ran the binding. It does not infer script order from filesystem timestamps. It captures `--log-file`, redacts option values before reporting, and requires the intentional error to appear without crashing mpv. Internal deadlines bound ffmpeg, marker waits, and shutdown. The test process guard kills and reaps children on failure.

## Integration status

- Persisted: `Settings.scripts` (`ScriptConfig`) and `Settings.forward_unmatched_keys` were added with serde defaults, so older `settings.json` files keep working. All edits use Nova's existing dirty/debounced save path; no settings row writes to disk per frame.
- UI: a collapsed **mpv Lua scripts** section shows the arbitrary-code warning, per-file enable/remove/missing/invalid state, an `Add .lua file…` picker, ordered `script-opts` key/value rows with inline validation, and the opt-in key-forwarding checkbox. The controls are disabled with a hint when the native backend is active.
- Launch: `MpvBackend::open` appends validated `--script=` entries and one merged `--script-opts=` after user mpv options and before `-- <media>`. `script` and `script-opts` are reserved option names. Discovery reruns on every open and a bad configuration fails closed with a displayed error.
- Keys: Nova's shortcuts claim their keys first; unconsumed presses are mapped and sent over the existing IPC queue. Text fields, menus/popups, the URL modal, settings/playlist panels and the volume popup block forwarding. The native backend never receives a `keypress`.
- Cleanup: unchanged mpv child shutdown still quits and reaps the process. Nova does not print raw script options; `redact_script_log()` is available wherever an mpv log is shown.

## Exact limitations

- mpv backend only. The native FFmpeg engine has no Lua runtime, no `mp.*` API and no key forwarding.
- No auto-download, URL, network path, UNC path, symlink, mpv config directory scan, or script directory picker in the UI. The `ScriptConfig.directories` API still exists for embedded hosts, but Nova's settings panel only adds single files.
- OSD/overlay calls draw on mpv's embedded video surface, not on Nova/egui. Scripts that create windows, rely on mpv's input window, or assume upstream mpv's OSC/console may not behave the same. Pixel stacking and layout-sensitive key bindings were not visually verified headlessly.
- Script key bindings conflict with Nova's own shortcuts; Nova wins and the unmatched-only toggle is off by default. Shifted punctuation/digits and keyboard layouts are not synthesized from logical key names.
- A missing script file is displayed but still makes validation fail closed until it is removed or restored. Script size/extension/path checks are resource limits, not a sandbox; loaded Lua has Nova's privileges.

## Verification status

Verified headlessly on Windows with real mpv 0.42 and ffmpeg: `cargo fmt --check`, `cargo check --all-targets`, `cargo test`, `cargo clippy --all-targets -- -D warnings`, and `cargo build --release`. Both Lua proof tests run with `--vo=null --ao=null` and skip cleanly when mpv or ffmpeg is absent. Not verified: GUI/Mica rendering, real keyboard focus on the embedded video HWND, and desktop OSD stacking.

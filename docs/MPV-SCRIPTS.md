# mpv Lua scripts in Nova

Nova can use the real mpv runtime for Lua scripts. The official Windows `mpv.exe` includes LuaJIT. Nova's native FFmpeg backend has no Lua engine and cannot run these scripts.

This change adds discovery, launch arguments, key mapping, tests, and documentation. It does not add a settings screen or wire scripts into playback yet.

Scripts execute arbitrary code with the privileges of the Nova process. Only enable scripts you trust. A script can read and change files, start processes, access the network, or control mpv. Nova does not sandbox Lua.

## Runtime and current scope

Use the mpv backend, not the native FFmpeg backend. Nova looks for `NOVA_MPV`, an `mpv.exe` beside Nova, `C:\Program Files\MPV Player\mpv.exe`, other standard install locations, and `mpv.exe` on `PATH`.

The real runtime provides mpv's Lua API, including properties, commands, events, timers, key bindings, the `mp.options` and `mp.utils` modules, and OSD calls. Compatibility is at the mpv API level. Nova's embedding still differs from upstream mpv's own window.

What still requires app wiring:

- A settings UI for adding files or directories and enabling individual scripts.
- Passing `ScriptConfig` into `MpvBackend::open` and appending its arguments.
- Forwarding unconsumed Nova key events to mpv.
- Deciding how mpv's video overlay interacts with Nova controls.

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

There is no script settings UI in this foundation change. An integration can construct the configuration and append it directly to the mpv command:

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

The example shows argument construction, not Nova's window or playback setup. Nova's mpv backend must supply its own video output, IPC, and lifecycle arguments.

To disable one script, including one found in a directory:

```rust
scripts.set_script_enabled(&script_path, false)?;
```

`build_launch_args()` returns one `--script=<absolute path>` argument for each enabled script, followed by at most one `--script-opts=` argument. `append_script_args()` adds those arguments to an existing `Command` without a shell. Call it before Nova's final `--` media separator.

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

`map_unconsumed_egui_event()` ignores key releases, repeats, and non-key events. mpv receives presses only. Unsupported keys return an error; the UI should ignore that key rather than guess.

mpv applies its own text-key normalization. In particular, Shift with digits or punctuation can produce a different text key, and keyboard layouts matter. This foundation maps logical names and modifiers but does not synthesize layout-specific shifted symbols. Verify layout-sensitive script bindings during UI integration.

## OSD and overlay behavior

`mp.set_osd_ass()` and the `osd-overlay` command target mpv's video overlay. With Nova's embedded mpv video output, that overlay belongs to the mpv video surface. It is not an egui overlay and does not automatically become a Nova window or dialog.

The headless proof checks that these APIs accept commands. It does not inspect pixels. Visual stacking, scaling, and interaction with Nova controls still need a desktop check.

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

The committed proof starts a unique IPC server and checks the log for it, but it does not claim an IPC round trip. Synchronous named-pipe writes blocked on the installed Windows mpv runtime during development. The F9 check therefore calls mpv's `keypress` command from Lua. Nova's production IPC key forwarding still needs an end-to-end check during app integration.

The test checks marker contents and modification times, including that the F9 marker follows the pause marker. It captures `--log-file`, redacts option values before reporting, and requires the intentional error to appear without crashing mpv. Internal deadlines bound ffmpeg, marker waits, and shutdown. The test process guard kills and reaps children on failure.

## Exact app integration checklist

1. Add a default `ScriptConfig` field to persisted settings. Keep the serde representation stable. Do not migrate or delete existing settings fields.
2. Add file and directory pickers. Show the arbitrary-code warning before enabling a script. List `discover_scripts()` results and call `set_script_enabled()` for each toggle.
3. Expose ordered script-option editing with the documented key rules and limits. Do not expose raw mpv command-line strings.
4. Disable or hide script controls on the native backend and explain that Lua requires the real mpv backend.
5. Pass the configuration into the mpv launch path. In `MpvBackend::open`, call `append_script_args()` after fixed backend arguments and before trusted extra arguments and the final `--` media separator.
6. Add `script` and `script-opts` to the mpv option table's reserved names so ordinary mpv options cannot replace Nova's explicit script list.
7. Keep `--no-config`. Do not add mpv config or script directories to the launch command. Re-run discovery before each launch and fail closed with the displayed validation error.
8. Preserve mpv child cleanup. A script startup or IPC failure must kill and reap the child. A Lua error should be reported from the log without terminating unrelated playback by itself.
9. Route mpv logs through `redact_script_log()` before displaying or persisting them. Never log the raw `--script-opts` argument.
10. Create a `KeyForwardingPolicy` from backend state, real video focus, and a user setting. Call its egui event method only after Nova's own input handling marks an event unconsumed.
11. Send mapped names through the existing mpv IPC as `["keypress", name]`. Verify a real IPC round trip, since the committed headless proof exercises mpv's input command but not pipe writes. Clear forwarding on backend changes, focus loss, menus, text entry, and IPC failure.
12. Check overlay stacking and layout-sensitive key bindings on the desktop. Keep the headless tests as API evidence, not visual evidence.
13. Run `cargo test --test mpv_scripts`, `cargo test`, and `cargo clippy --all-targets -- -D warnings` without launching the GUI.

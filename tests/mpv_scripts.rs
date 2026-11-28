//! Script argument, input mapping, and real-mpv Lua compatibility tests.
//! The mpv proof is headless and skips when mpv or ffmpeg is unavailable.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nova_player::mpv_scripts::{
    build_launch_args, mpv_key_name, mpv_key_name_egui, redact_script_log, KeyForwardingPolicy,
    KeyModifiers, ScriptConfig, ScriptOption, MAX_SCRIPTS, MAX_SCRIPT_BYTES, MAX_SCRIPT_OPTIONS,
    MAX_SCRIPT_OPTION_KEY_BYTES, MAX_SCRIPT_OPTION_VALUE_BYTES, MAX_SCRIPT_OPTS_BYTES,
};
use serde_json::{json, Value};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join("opencode").join(format!(
            "nova-mpv-scripts-{label}-{}-{nanos}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).expect("create test directory");
        Self(path)
    }

    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write(path: &Path, text: &str) {
    fs::write(path, text).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
}

fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path).expect("canonical path")
}

fn option(key: &str, value: &str) -> ScriptOption {
    ScriptOption {
        key: key.to_owned(),
        value: value.to_owned(),
    }
}

#[test]
fn discovery_is_ordered_deduplicated_and_disable_is_per_script() {
    let temp = TempDir::new("discovery");
    let scripts = temp.join("scripts");
    fs::create_dir(&scripts).unwrap();
    let z = temp.join("z.lua");
    let a = scripts.join("a.lua");
    let b = scripts.join("b.lua");
    write(&z, "-- z");
    write(&a, "-- a");
    write(&b, "-- b");
    write(&scripts.join("notes.txt"), "not a script");
    fs::create_dir(scripts.join("nested")).unwrap();
    write(
        &scripts.join("nested/c.lua"),
        "-- not recursively discovered",
    );

    let mut config = ScriptConfig {
        files: vec![z.clone(), a.clone()],
        directories: vec![scripts],
        ..ScriptConfig::default()
    };
    let found = config.discover_scripts().unwrap();
    assert_eq!(
        found.iter().map(|s| s.path.clone()).collect::<Vec<_>>(),
        vec![canonical(&z), canonical(&a), canonical(&b)]
    );
    assert!(found.iter().all(|s| s.enabled));

    config.set_script_enabled(&a, false).unwrap();
    assert!(!config.discover_scripts().unwrap()[1].enabled);
    assert_eq!(
        build_launch_args(&config).unwrap(),
        vec![
            format!("--script={}", canonical(&z).display()),
            format!("--script={}", canonical(&b).display()),
        ]
    );
    config.set_script_enabled(&a, true).unwrap();
    assert!(config.discover_scripts().unwrap().iter().all(|s| s.enabled));
}

#[test]
fn launch_options_use_mpv_fixed_length_quoting_and_preserve_order() {
    let temp = TempDir::new("options");
    let script = temp.join("probe.lua");
    write(&script, "-- probe");
    let config = ScriptConfig {
        files: vec![script.clone()],
        script_options: vec![
            option("plain", "yes"),
            option("commas", r#"a,b\c"d"#),
            option("empty", ""),
            option("special", "%[x]"),
        ],
        ..ScriptConfig::default()
    };
    assert_eq!(
        build_launch_args(&config).unwrap(),
        vec![
            format!("--script={}", canonical(&script).display()),
            concat!(
                "--script-opts=plain=yes,",
                "commas=%7%a,b\\c\"d,empty=%0%,special=%4%%[x]"
            )
            .to_owned(),
        ]
    );
}

#[test]
fn invalid_script_options_fail_closed() {
    let temp = TempDir::new("invalid-options");
    let script = temp.join("probe.lua");
    write(&script, "-- probe");
    let config = |options| ScriptConfig {
        files: vec![script.clone()],
        script_options: options,
        ..ScriptConfig::default()
    };

    for value in ["line\nfeed", "carriage\rreturn", "nul\0byte"] {
        let error = build_launch_args(&config(vec![option("probe-value", value)])).unwrap_err();
        assert!(error.to_string().contains("invalid script option value"));
    }
    for key in ["", "bad,key", "bad=key", "bad key"] {
        let error = build_launch_args(&config(vec![option(key, "yes")])).unwrap_err();
        assert!(error.to_string().contains("invalid script option key"));
    }
    let long_key = "k".repeat(MAX_SCRIPT_OPTION_KEY_BYTES + 1);
    assert!(build_launch_args(&config(vec![option(&long_key, "yes")])).is_err());
    let long_value = "v".repeat(MAX_SCRIPT_OPTION_VALUE_BYTES + 1);
    assert!(build_launch_args(&config(vec![option("probe", &long_value)])).is_err());
    assert!(build_launch_args(&config(vec![option("same", "1"), option("same", "2")])).is_err());
    assert!(build_launch_args(&config(
        (0..MAX_SCRIPT_OPTIONS + 1)
            .map(|i| option(&format!("k{i}"), "v"))
            .collect()
    ))
    .is_err());
    let total_overflow = (0..4)
        .map(|i| option(&format!("k{i}"), &"v".repeat(MAX_SCRIPT_OPTION_VALUE_BYTES)))
        .collect();
    let error = build_launch_args(&config(total_overflow)).unwrap_err();
    assert!(error
        .to_string()
        .contains(&MAX_SCRIPT_OPTS_BYTES.to_string()));
}

#[test]
fn discovery_enforces_extension_size_count_and_local_file_rules() {
    let temp = TempDir::new("limits");
    let text = temp.join("not-lua.txt");
    write(&text, "-- no");
    let mut config = ScriptConfig {
        files: vec![text],
        ..ScriptConfig::default()
    };
    assert!(build_launch_args(&config)
        .unwrap_err()
        .to_string()
        .contains(".lua"));

    config.files = vec![PathBuf::from("https://example.invalid/probe.lua")];
    assert!(build_launch_args(&config)
        .unwrap_err()
        .to_string()
        .contains("URL"));
    config.files = vec![temp.join("missing.lua")];
    assert!(build_launch_args(&config).is_err());

    let large = temp.join("large.lua");
    write(&large, "-- large");
    File::options()
        .write(true)
        .open(&large)
        .unwrap()
        .set_len(MAX_SCRIPT_BYTES + 1)
        .unwrap();
    config.files = vec![large];
    assert!(build_launch_args(&config)
        .unwrap_err()
        .to_string()
        .contains("too large"));

    config.files = (0..MAX_SCRIPTS + 1)
        .map(|i| {
            let path = temp.join(format!("{i}.lua"));
            write(&path, "-- bounded");
            path
        })
        .collect();
    assert!(build_launch_args(&config)
        .unwrap_err()
        .to_string()
        .contains("too many"));
}

#[test]
fn script_file_symlinks_are_rejected() {
    let temp = TempDir::new("symlink");
    let scripts = temp.join("scripts");
    fs::create_dir(&scripts).unwrap();
    let outside = temp.join("outside.lua");
    write(&outside, "-- outside");
    let link = scripts.join("linked.lua");
    if let Err(error) = std::os::windows::fs::symlink_file(&outside, &link) {
        eprintln!("SKIP symlink rejection check: Windows denied symlink creation: {error}");
        return;
    }
    let config = ScriptConfig {
        directories: vec![scripts],
        ..ScriptConfig::default()
    };
    let error = build_launch_args(&config).unwrap_err();
    assert!(error.to_string().contains("not a link"));
}

#[test]
fn log_redaction_removes_all_nonempty_option_values() {
    let config = ScriptConfig {
        script_options: vec![
            option("probe-token", "private-test-token"),
            option("probe-empty", ""),
        ],
        ..ScriptConfig::default()
    };
    let redacted = redact_script_log(
        "error: private-test-token; key=probe-token; keep this text",
        &config,
    );
    assert!(!redacted.contains("private-test-token"));
    assert!(redacted.contains("[redacted]"));
    assert!(redacted.contains("keep this text"));
}

#[test]
fn native_key_mapping_covers_letters_digits_functions_navigation_and_punctuation() {
    for key in 'a'..='z' {
        assert_eq!(
            mpv_key_name(&key.to_string(), KeyModifiers::default()).unwrap(),
            key.to_string()
        );
    }
    assert_eq!(mpv_key_name("A", KeyModifiers::default()).unwrap(), "a");
    for digit in '0'..='9' {
        assert_eq!(
            mpv_key_name(&digit.to_string(), KeyModifiers::default()).unwrap(),
            digit.to_string()
        );
    }
    for number in 1..=12 {
        let name = format!("F{number}");
        assert_eq!(mpv_key_name(&name, KeyModifiers::default()).unwrap(), name);
    }
    for (native, mpv) in [
        ("ArrowUp", "UP"),
        ("Down", "DOWN"),
        ("ArrowLeft", "LEFT"),
        ("Right", "RIGHT"),
        ("Space", "SPACE"),
        ("Enter", "ENTER"),
        ("Esc", "ESC"),
        ("Tab", "TAB"),
        ("Backspace", "BACKSPACE"),
        ("Delete", "DEL"),
        ("Home", "HOME"),
        ("End", "END"),
        ("PageUp", "PGUP"),
        ("PageDown", "PGDWN"),
        ("Quote", "'"),
        ("Backslash", "\\"),
        ("Equals", "="),
        ("KeyP", "p"),
        ("Digit7", "7"),
    ] {
        assert_eq!(mpv_key_name(native, KeyModifiers::default()).unwrap(), mpv);
    }
    for punctuation in "!\"#$%&'()*+,-./:;<=>?@[\\]^_`{|}~".chars() {
        assert_eq!(
            mpv_key_name(&punctuation.to_string(), KeyModifiers::default()).unwrap(),
            punctuation.to_string()
        );
    }
    assert_eq!(
        mpv_key_name(
            "p",
            KeyModifiers {
                ctrl: true,
                shift: true,
                ..KeyModifiers::default()
            },
        )
        .unwrap(),
        "Ctrl+Shift+p"
    );
    assert_eq!(
        mpv_key_name(
            "UP",
            KeyModifiers {
                ctrl: true,
                alt: true,
                shift: true,
                meta: true,
            },
        )
        .unwrap(),
        "Ctrl+Alt+Shift+Meta+UP"
    );
    for invalid in ["F13", "Ctrl", "é", "not-a-key"] {
        assert!(mpv_key_name(invalid, KeyModifiers::default()).is_err());
    }
}

#[test]
fn egui_mapping_and_forwarding_policy_are_safe_by_default() {
    assert_eq!(
        mpv_key_name_egui(egui::Key::P, egui::Modifiers::CTRL | egui::Modifiers::SHIFT).unwrap(),
        "Ctrl+Shift+p"
    );
    assert_eq!(
        mpv_key_name_egui(egui::Key::Questionmark, egui::Modifiers::NONE).unwrap(),
        "?"
    );
    assert_eq!(
        mpv_key_name_egui(egui::Key::PageDown, egui::Modifiers::NONE).unwrap(),
        "PGDWN"
    );
    assert_eq!(
        mpv_key_name_egui(egui::Key::F9, egui::Modifiers::COMMAND).unwrap(),
        "Ctrl+F9"
    );

    let active = KeyForwardingPolicy {
        mpv_active: true,
        video_focused: true,
        ..KeyForwardingPolicy::default()
    };
    assert_eq!(
        KeyForwardingPolicy::default()
            .map_unconsumed_key("F9", KeyModifiers::default(), false)
            .unwrap(),
        None
    );
    assert_eq!(
        active
            .map_unconsumed_key("F9", KeyModifiers::default(), true)
            .unwrap(),
        None
    );
    assert_eq!(
        KeyForwardingPolicy {
            video_focused: true,
            ..KeyForwardingPolicy::default()
        }
        .map_unconsumed_key("F9", KeyModifiers::default(), false)
        .unwrap(),
        None
    );
    assert_eq!(
        KeyForwardingPolicy {
            mpv_active: true,
            ..KeyForwardingPolicy::default()
        }
        .map_unconsumed_key("F9", KeyModifiers::default(), false)
        .unwrap(),
        None
    );
    assert_eq!(
        KeyForwardingPolicy {
            enabled: false,
            ..active
        }
        .map_unconsumed_key("F9", KeyModifiers::default(), false)
        .unwrap(),
        None
    );
    assert_eq!(
        active
            .map_unconsumed_key("F9", KeyModifiers::default(), false)
            .unwrap(),
        Some("F9".to_owned())
    );

    let event = |pressed, repeat| egui::Event::Key {
        key: egui::Key::F9,
        physical_key: None,
        pressed,
        repeat,
        modifiers: egui::Modifiers::NONE,
    };
    assert_eq!(
        active
            .map_unconsumed_egui_event(&event(true, false), false)
            .unwrap(),
        Some("F9".to_owned())
    );
    assert_eq!(
        active
            .map_unconsumed_egui_event(&event(false, false), false)
            .unwrap(),
        None
    );
    assert_eq!(
        active
            .map_unconsumed_egui_event(&event(true, true), false)
            .unwrap(),
        None
    );
    assert_eq!(
        active
            .map_unconsumed_egui_event(&egui::Event::Text("x".into()), false)
            .unwrap(),
        None
    );
}

#[test]
fn real_mpv_lua_api_matrix_runs_headless() {
    let Some(mpv) = nova_player::mpv::find_mpv() else {
        eprintln!("SKIP real mpv Lua API matrix: mpv.exe is unavailable");
        return;
    };
    let Some(ffmpeg) = find_ffmpeg() else {
        eprintln!("SKIP real mpv Lua API matrix: ffmpeg is unavailable on PATH");
        return;
    };

    let temp = TempDir::new("proof");
    let scripts = temp.join("scripts");
    let markers = temp.join("markers");
    fs::create_dir(&scripts).unwrap();
    fs::create_dir(&markers).unwrap();
    let video = temp.join("one-second.mp4");
    let log = temp.join("mpv.log");
    let marker_dir = lua_string(&markers);

    let sources = [
        (
            "01_event.lua",
            format!(
                r#"{LUA_PREFIX}
mp.register_event("file-loaded", function()
    mark("event=file-loaded\n")
end)
"#,
            ),
        ),
        (
            "02_commands.lua",
            format!(
                r#"{LUA_PREFIX}
mp.register_event("file-loaded", function()
    mp.command("set volume 37")
    mp.add_timeout(0.15, function()
        mp.command("set pause yes")
        local paused = mp.get_property_native("pause")
        local volume = mp.get_property_native("volume")
        mark(string.format("commands=pause:%s,volume:%.0f\n", tostring(paused), volume))
    end)
end)
"#,
            ),
        ),
        (
            "03_observer.lua",
            format!(
                r#"{LUA_PREFIX}
mp.observe_property("time-pos", "number", function(name, value)
    if value then
        mark(string.format("observer=time-pos:%.6f\n", value))
    end
end)
"#,
            ),
        ),
        (
            "04_key.lua",
            format!(
                r#"{LUA_PREFIX}
mp.add_key_binding("F9", "nova-script-test-f9", function()
    mark("key=F9\n")
end)
"#,
            ),
        ),
        (
            "05_options.lua",
            format!(
                r#"{LUA_PREFIX}
local options = { commas = "", empty = "", special = "" }
require("mp.options").read_options(options, mp.get_script_name())
mark(string.format("options=%s|%s|%s\n", options.commas, options.empty, options.special))
"#,
            ),
        ),
        (
            "06_utils_osd.lua",
            format!(
                r#"{LUA_PREFIX}
mp.register_event("file-loaded", function()
    local osd_ok = pcall(mp.set_osd_ass, 64, 48, "{{\\an8}}Nova")
    local overlay_ok = mp.command_native({
        _name = "osd-overlay", id = 2, format = "ass-events",
        data = "{{\\an8}}Nova overlay", res_x = 64, res_y = 48,
    })
    local wrote = mark("")
    mark(string.format("utils=write:%s,osd:%s,overlay:%s\n", tostring(wrote), tostring(osd_ok), tostring(overlay_ok)))
end)
"#,
            ),
        ),
        (
            "99_broken.lua",
            format!(
                r#"{LUA_PREFIX}
local options = { secret = "" }
require("mp.options").read_options(options, mp.get_script_name())
mark("broken=entered\n")
error("intentional Nova script failure: " .. options.secret)
"#,
            ),
        ),
    ];
    let mut files = Vec::new();
    for (name, source) in sources {
        let marker = match name {
            "01_event.lua" => "event.marker",
            "02_commands.lua" => "commands.marker",
            "03_observer.lua" => "observer.marker",
            "04_key.lua" => "key.marker",
            "05_options.lua" => "options.marker",
            "06_utils_osd.lua" => "utils-osd.marker",
            "99_broken.lua" => "broken.marker",
            _ => unreachable!("unknown proof script"),
        };
        let source = source.replacen("MARKER_DIR", &marker_dir, 1).replacen(
            "SCRIPT_MARKER",
            &lua_string(Path::new(marker)),
            1,
        );
        let path = scripts.join(name);
        write(&path, &source);
        files.push(path);
    }
    let secret = "private-test-token";
    let config = ScriptConfig {
        files,
        script_options: vec![
            option("05_options-commas", r#"a,b\c"d"#),
            option("05_options-empty", ""),
            option("05_options-special", "%[x]"),
            option("99_broken-secret", secret),
        ],
        ..ScriptConfig::default()
    };
    let script_args = build_launch_args(&config).unwrap();
    assert_eq!(script_args.len(), 8);

    run_ffmpeg(&ffmpeg, &video);
    let started = SystemTime::now();
    let start_instant = Instant::now();
    let pipe_name = format!(
        "nova-mpv-script-proof-{}-{}",
        std::process::id(),
        started
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let pipe = format!(r"\\.\pipe\{pipe_name}");
    let mut command = Command::new(&mpv);
    command
        .arg("--vo=null")
        .arg("--ao=null")
        .arg("--no-config")
        .arg("--idle=no")
        .arg("--keep-open=no")
        .arg("--force-window=no")
        .arg("--terminal=no")
        .arg("--osc=no")
        .arg("--input-default-bindings=no")
        .arg("--msg-level=all=warn")
        .arg(format!("--input-ipc-server={pipe}"))
        .arg(format!("--log-file={}", log.display()))
        .args(&script_args)
        .arg("--")
        .arg(&video)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let child = command.spawn().expect("start real mpv");
    let mut run = MpvRun {
        child,
        ipc: None,
        reader: None,
    };
    run.connect(&pipe);

    let initial = [
        "event.marker",
        "commands.marker",
        "observer.marker",
        "options.marker",
        "utils-osd.marker",
        "broken.marker",
    ];
    let proof = (|| -> Result<Duration, String> {
        let mut times = wait_for_markers(&mut run, &markers, &initial)?;
        let key_sent = SystemTime::now();
        run.command(json!(["keypress", "F9"]))?;
        times.extend(wait_for_markers(&mut run, &markers, &["key.marker"])?);
        let expected = [
            ("event.marker", "event=file-loaded\n"),
            ("key.marker", "key=F9\n"),
            ("options.marker", "options=a,b\\c\"d||%[x]\n"),
            ("utils-osd.marker", "utils=write:true,osd:true,overlay:true\n"),
            ("broken.marker", "broken=entered\n"),
        ];
        for (name, text) in expected {
            let actual =
                fs::read_to_string(markers.join(name)).map_err(|e| format!("read {name}: {e}"))?;
            if actual != text {
                return Err(format!("unexpected {name}: {actual:?}, expected {text:?}"));
            }
        }
        let commands = fs::read_to_string(markers.join("commands.marker"))
            .map_err(|e| format!("read commands marker: {e}"))?;
        if commands != "commands=pause:yes,volume:37\n" {
            return Err(format!("unexpected commands marker: {commands:?}"));
        }
        let observer = fs::read_to_string(markers.join("observer.marker"))
            .map_err(|e| format!("read observer marker: {e}"))?;
        if !observer.starts_with("observer=time-pos:") {
            return Err(format!("unexpected observer marker: {observer:?}"));
        }
        for (name, modified) in &times {
            if modified.duration_since(started).is_err() {
                return Err(format!("{name} predates the mpv run"));
            }
        }
        if times["key.marker"] < key_sent {
            return Err("F9 marker predates the IPC keypress".to_owned());
        }
        let elapsed = start_instant.elapsed();
        if elapsed >= Duration::from_secs(20) {
            return Err(format!("proof exceeded its 20 second budget: {elapsed:?}"));
        }
        Ok(elapsed)
    })();

    let quit_result = run.quit_and_wait(Duration::from_secs(3));
    let log_text = fs::read_to_string(&log).unwrap_or_default();
    let redacted = redact_script_log(&log_text, &config);
    let elapsed = proof.unwrap_or_else(|error| {
        panic!("mpv Lua proof failed: {error}\nRedacted mpv log:\n{redacted}")
    });
    let status = quit_result.unwrap_or_else(|error| {
        panic!("mpv did not shut down cleanly: {error}\nRedacted mpv log:\n{redacted}")
    });
    assert!(
        status.success(),
        "mpv exited with {status}\nRedacted mpv log:\n{redacted}"
    );
    assert!(
        redacted.contains("intentional Nova script failure"),
        "missing Lua error in log:\n{redacted}"
    );
    assert!(
        redacted.contains("[redacted]"),
        "script option secret was not redacted:\n{redacted}"
    );
    assert!(
        !redacted.contains(secret),
        "script option secret leaked into the log"
    );
    println!(
        "real mpv Lua API proof: {} passed in {elapsed:?}",
        mpv.display()
    );
    for line in redacted
        .lines()
        .filter(|line| line.contains("intentional Nova script failure"))
    {
        println!("expected mpv script error: {line}");
    }
}

const LUA_PREFIX: &str = r#"
local utils = require("mp.utils")
local marker_dir = MARKER_DIR
local function mark(text)
    local path = utils.join_path(marker_dir, SCRIPT_MARKER)
    if utils.write_file then
        return utils.write_file("file://" .. path, text)
    end
    -- shortcut: io.open covers mpv 0.42, remove this if write_file returns.
    local file, err = io.open(path, "wb")
    if not file then
        mp.msg.error(err)
        return false
    end
    local wrote = file:write(text)
    file:close()
    return wrote ~= nil and utils.file_info(path) ~= nil
end
"#;

fn lua_string(path: &Path) -> String {
    let text = path.to_str().expect("UTF-8 test path");
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

fn find_ffmpeg() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        let sidecar = exe.with_file_name("ffmpeg.exe");
        if sidecar.is_file() {
            return Some(sidecar);
        }
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join("ffmpeg.exe"))
            .find(|path| path.is_file())
    })
}

fn run_ffmpeg(ffmpeg: &Path, output: &Path) {
    let mut child = Command::new(ffmpeg)
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=1:size=64x48:rate=10",
            "-c:v",
            "mpeg4",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(output)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start ffmpeg");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = child.try_wait().expect("poll ffmpeg") {
            assert!(
                status.success(),
                "ffmpeg failed to generate {}",
                output.display()
            );
            return;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("ffmpeg exceeded its 5 second budget");
        }
        thread::sleep(Duration::from_millis(10));
    }
}

struct MpvRun {
    child: Child,
    ipc: Option<IpcClient>,
    reader: Option<JoinHandle<()>>,
}

impl MpvRun {
    fn connect(&mut self, pipe: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let file = loop {
            match OpenOptions::new().read(true).write(true).open(pipe) {
                Ok(file) => break file,
                Err(_) if self.child.try_wait().expect("poll mpv").is_some() => {
                    panic!("mpv exited before opening its IPC pipe");
                }
                Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                Err(error) => panic!("mpv IPC pipe did not appear: {error}"),
            }
        };
        let writer = file.try_clone().expect("clone mpv IPC writer");
        let reader_file = file.try_clone().expect("clone mpv IPC reader");
        let (tx, rx) = mpsc::channel();
        self.reader = Some(thread::spawn(move || {
            for line in BufReader::new(reader_file).lines() {
                match line {
                    Ok(line) if tx.send(line).is_ok() => {}
                    _ => break,
                }
            }
        }));
        self.ipc = Some(IpcClient {
            writer,
            responses: rx,
            next_id: 1,
        });
    }

    fn command(&mut self, command: Value) -> Result<Value, String> {
        self.ipc
            .as_mut()
            .expect("connected mpv IPC")
            .command(command)
    }

    fn quit_and_wait(&mut self, timeout: Duration) -> Result<ExitStatus, String> {
        let result = self.command(json!(["quit"]));
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait().map_err(|e| e.to_string())? {
                return result.map(|_| status);
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                return Err("mpv exceeded its shutdown budget".to_owned());
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for MpvRun {
    fn drop(&mut self) {
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        self.ipc.take();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

struct IpcClient {
    writer: File,
    responses: Receiver<String>,
    next_id: i64,
}

impl IpcClient {
    fn command(&mut self, command: Value) -> Result<Value, String> {
        let request_id = self.next_id;
        self.next_id += 1;
        let mut line = serde_json::to_vec(&json!({
            "command": command,
            "request_id": request_id,
        }))
        .map_err(|e| e.to_string())?;
        line.push(b'\n');
        self.writer.write_all(&line).map_err(|e| e.to_string())?;
        self.writer.flush().map_err(|e| e.to_string())?;
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let line = self
                .responses
                .recv_timeout(remaining)
                .map_err(|_| "mpv IPC reply timed out".to_owned())?;
            let message: Value = serde_json::from_str(&line).map_err(|e| e.to_string())?;
            if message.get("request_id").and_then(Value::as_i64) != Some(request_id) {
                continue;
            }
            if message.get("error").and_then(Value::as_str) != Some("success") {
                return Err(format!("mpv rejected {:?}: {message}", command));
            }
            return Ok(message);
        }
    }
}

fn wait_for_markers(
    run: &mut MpvRun,
    directory: &Path,
    names: &[&str],
) -> Result<BTreeMap<String, SystemTime>, String> {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if run.child.try_wait().map_err(|e| e.to_string())?.is_some() {
            return Err("mpv exited before writing every marker".to_owned());
        }
        let mut found = BTreeMap::new();
        for name in names {
            let path = directory.join(name);
            if path.is_file() {
                found.insert(
                    (*name).to_owned(),
                    fs::metadata(path)
                        .map_err(|e| e.to_string())?
                        .modified()
                        .map_err(|e| e.to_string())?,
                );
            }
        }
        if found.len() == names.len() {
            return Ok(found);
        }
        if Instant::now() >= deadline {
            let missing: Vec<&str> = names
                .iter()
                .copied()
                .filter(|name| !found.contains_key(*name))
                .collect();
            return Err(format!("timed out waiting for markers: {missing:?}"));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

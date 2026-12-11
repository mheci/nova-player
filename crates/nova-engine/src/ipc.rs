//! MPV-compatible JSON-RPC line protocol with zero external dependencies.
//!
//! Includes a pure-Rust JSON parser/serializer with strict DoS bounds
//! (`MAX_IPC_LINE_BYTES`, `MAX_JSON_DEPTH`) and automatic redaction of magnet
//! links, remote URLs, and inline credentials in error and `Debug` output.

use std::collections::BTreeMap;
use std::fmt;

/// Maximum accepted IPC JSON line length in bytes (64 KiB).
pub const MAX_IPC_LINE_BYTES: usize = 64 * 1024;

/// Maximum JSON container nesting depth accepted by the parser.
pub const MAX_JSON_DEPTH: usize = 16;

/// JSON value used for MPV-compatible IPC properties, command args, and payloads.
#[derive(Clone, PartialEq)]
pub enum IpcValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
    Array(Vec<IpcValue>),
    Object(BTreeMap<String, IpcValue>),
}

impl fmt::Debug for IpcValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => f.write_str("Null"),
            Self::Bool(v) => f.debug_tuple("Bool").field(v).finish(),
            Self::Int(v) => f.debug_tuple("Int").field(v).finish(),
            Self::Float(v) => f.debug_tuple("Float").field(v).finish(),
            Self::String(s) => f.debug_tuple("String").field(&redact_sensitive(s)).finish(),
            Self::Array(items) => f.debug_tuple("Array").field(items).finish(),
            Self::Object(map) => f.debug_tuple("Object").field(map).finish(),
        }
    }
}

impl IpcValue {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Float(v) => Some(*v),
            Self::Int(v) => Some(*v as f64),
            _ => None,
        }
    }

    /// Serialize this value to compact valid JSON.
    pub fn to_json(&self) -> String {
        let mut out = String::new();
        self.write_json(&mut out);
        out
    }

    /// Parse a single JSON value with strict depth and byte-length guards.
    pub fn parse_json(input: &str) -> Result<Self, IpcError> {
        if input.len() > MAX_IPC_LINE_BYTES {
            return Err(IpcError::LineTooLong {
                bytes: input.len(),
                max_bytes: MAX_IPC_LINE_BYTES,
            });
        }
        let mut parser = JsonParser::new(input);
        let value = parser.parse_value(0)?;
        parser.skip_ws();
        if !parser.is_eof() {
            return Err(IpcError::InvalidJson(format!(
                "trailing data at byte {}",
                parser.pos
            )));
        }
        Ok(value)
    }

    fn write_json(&self, out: &mut String) {
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(true) => out.push_str("true"),
            Self::Bool(false) => out.push_str("false"),
            Self::Int(n) => out.push_str(&n.to_string()),
            Self::Float(v) => {
                if v.is_finite() {
                    let s = v.to_string();
                    out.push_str(&s);
                    if !s.contains('.') && !s.contains('e') && !s.contains('E') {
                        out.push_str(".0");
                    }
                } else {
                    out.push_str("null");
                }
            }
            Self::String(s) => write_json_string(s, out),
            Self::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.write_json(out);
                }
                out.push(']');
            }
            Self::Object(map) => {
                out.push('{');
                for (i, (k, v)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_json_string(k, out);
                    out.push(':');
                    v.write_json(out);
                }
                out.push('}');
            }
        }
    }
}

/// Screenshot capture target for IPC `screenshot` command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenshotMode {
    Source,
    Rendered,
}

/// Load behavior for IPC `loadfile` command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadFileMode {
    Replace,
    Append,
    AppendPlay,
}

/// Typed MPV-compatible IPC commands.
#[derive(Clone, PartialEq)]
pub enum IpcCommand {
    GetProperty {
        name: String,
    },
    SetProperty {
        name: String,
        value: IpcValue,
    },
    Play,
    Pause,
    TogglePause,
    Seek {
        seconds: f64,
        relative: bool,
    },
    FrameStep {
        backward: bool,
    },
    AbLoop {
        start: Option<f64>,
        end: Option<f64>,
        clear: bool,
    },
    CycleRenderer {
        target: Option<String>,
    },
    CycleScaler {
        target: Option<String>,
    },
    SetEq {
        parameter: String,
        value: f64,
    },
    SetAudioDelay {
        seconds: f64,
    },
    Screenshot {
        mode: ScreenshotMode,
    },
    LoadFile {
        target: String,
        mode: LoadFileMode,
    },
    Quit {
        code: i32,
    },
    GetStats,
}

impl fmt::Debug for IpcCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GetProperty { name } => {
                f.debug_struct("GetProperty").field("name", name).finish()
            }
            Self::SetProperty { name, value } => f
                .debug_struct("SetProperty")
                .field("name", name)
                .field("value", value)
                .finish(),
            Self::Play => f.write_str("Play"),
            Self::Pause => f.write_str("Pause"),
            Self::TogglePause => f.write_str("TogglePause"),
            Self::Seek { seconds, relative } => f
                .debug_struct("Seek")
                .field("seconds", seconds)
                .field("relative", relative)
                .finish(),
            Self::FrameStep { backward } => f
                .debug_struct("FrameStep")
                .field("backward", backward)
                .finish(),
            Self::AbLoop { start, end, clear } => f
                .debug_struct("AbLoop")
                .field("start", start)
                .field("end", end)
                .field("clear", clear)
                .finish(),
            Self::CycleRenderer { target } => f
                .debug_struct("CycleRenderer")
                .field("target", target)
                .finish(),
            Self::CycleScaler { target } => f
                .debug_struct("CycleScaler")
                .field("target", target)
                .finish(),
            Self::SetEq { parameter, value } => f
                .debug_struct("SetEq")
                .field("parameter", parameter)
                .field("value", value)
                .finish(),
            Self::SetAudioDelay { seconds } => f
                .debug_struct("SetAudioDelay")
                .field("seconds", seconds)
                .finish(),
            Self::Screenshot { mode } => f.debug_struct("Screenshot").field("mode", mode).finish(),
            Self::LoadFile { target, mode } => f
                .debug_struct("LoadFile")
                .field("target", &redact_sensitive(target))
                .field("mode", mode)
                .finish(),
            Self::Quit { code } => f.debug_struct("Quit").field("code", code).finish(),
            Self::GetStats => f.write_str("GetStats"),
        }
    }
}

impl IpcCommand {
    /// Convert command back to MPV-style `"command": [...]` array representation.
    pub fn to_command_array(&self) -> Vec<IpcValue> {
        match self {
            Self::GetProperty { name } => vec![
                IpcValue::String("get_property".into()),
                IpcValue::String(name.clone()),
            ],
            Self::SetProperty { name, value } => vec![
                IpcValue::String("set_property".into()),
                IpcValue::String(name.clone()),
                value.clone(),
            ],
            Self::Play => vec![IpcValue::String("play".into())],
            Self::Pause => vec![IpcValue::String("pause".into())],
            Self::TogglePause => vec![IpcValue::String("toggle-pause".into())],
            Self::Seek { seconds, relative } => vec![
                IpcValue::String("seek".into()),
                IpcValue::Float(*seconds),
                IpcValue::String(if *relative { "relative" } else { "absolute" }.into()),
            ],
            Self::FrameStep { backward: false } => vec![IpcValue::String("frame-step".into())],
            Self::FrameStep { backward: true } => vec![IpcValue::String("frame-back-step".into())],
            Self::AbLoop {
                start: None,
                end: None,
                clear: false,
            } => vec![IpcValue::String("ab-loop".into())],
            Self::AbLoop { clear: true, .. } => vec![
                IpcValue::String("ab-loop".into()),
                IpcValue::String("clear".into()),
            ],
            Self::AbLoop {
                start: Some(a),
                end: Some(b),
                clear: false,
            } => vec![
                IpcValue::String("ab-loop".into()),
                IpcValue::Float(*a),
                IpcValue::Float(*b),
            ],
            Self::AbLoop { .. } => vec![IpcValue::String("ab-loop".into())],
            Self::CycleRenderer { target } => {
                let mut v = vec![IpcValue::String("cycle-renderer".into())];
                if let Some(t) = target {
                    v.push(IpcValue::String(t.clone()));
                }
                v
            }
            Self::CycleScaler { target } => {
                let mut v = vec![IpcValue::String("cycle-scaler".into())];
                if let Some(t) = target {
                    v.push(IpcValue::String(t.clone()));
                }
                v
            }
            Self::SetEq { parameter, value } => vec![
                IpcValue::String("set-eq".into()),
                IpcValue::String(parameter.clone()),
                IpcValue::Float(*value),
            ],
            Self::SetAudioDelay { seconds } => vec![
                IpcValue::String("set-audio-delay".into()),
                IpcValue::Float(*seconds),
            ],
            Self::Screenshot { mode } => vec![
                IpcValue::String("screenshot".into()),
                IpcValue::String(
                    match mode {
                        ScreenshotMode::Source => "source",
                        ScreenshotMode::Rendered => "rendered",
                    }
                    .into(),
                ),
            ],
            Self::LoadFile { target, mode } => vec![
                IpcValue::String("loadfile".into()),
                IpcValue::String(target.clone()),
                IpcValue::String(
                    match mode {
                        LoadFileMode::Replace => "replace",
                        LoadFileMode::Append => "append",
                        LoadFileMode::AppendPlay => "append-play",
                    }
                    .into(),
                ),
            ],
            Self::Quit { code } => {
                if *code == 0 {
                    vec![IpcValue::String("quit".into())]
                } else {
                    vec![
                        IpcValue::String("quit".into()),
                        IpcValue::Int(i64::from(*code)),
                    ]
                }
            }
            Self::GetStats => vec![IpcValue::String("get-stats".into())],
        }
    }

    /// Safe one-line summary with URLs, magnets, and credentials redacted.
    pub fn redacted_summary(&self) -> String {
        format!("{self:?}")
    }
}

/// Incoming MPV-compatible JSON-RPC request line.
#[derive(Debug, Clone, PartialEq)]
pub struct IpcRequest {
    pub request_id: Option<u64>,
    pub command: IpcCommand,
}

impl IpcRequest {
    pub fn new(command: IpcCommand, request_id: Option<u64>) -> Self {
        Self {
            request_id,
            command,
        }
    }

    /// Parse one newline-delimited JSON-RPC request line.
    pub fn parse_line(line: &str) -> Result<Self, IpcError> {
        if line.len() > MAX_IPC_LINE_BYTES {
            return Err(IpcError::LineTooLong {
                bytes: line.len(),
                max_bytes: MAX_IPC_LINE_BYTES,
            });
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Err(IpcError::InvalidJson("empty IPC line".into()));
        }
        let value = IpcValue::parse_json(trimmed)?;
        let IpcValue::Object(map) = value else {
            return Err(IpcError::InvalidRequest(
                "root JSON value must be an object".into(),
            ));
        };

        let request_id = match map.get("request_id") {
            None | Some(IpcValue::Null) => None,
            Some(IpcValue::Int(n)) if *n >= 0 => Some(*n as u64),
            _ => {
                return Err(IpcError::InvalidRequest(
                    "request_id must be a non-negative integer".into(),
                ));
            }
        };

        let Some(IpcValue::Array(cmd_arr)) = map.get("command") else {
            return Err(IpcError::InvalidRequest(
                "missing or non-array 'command' field".into(),
            ));
        };
        let command = parse_command_array(cmd_arr)?;
        Ok(Self {
            request_id,
            command,
        })
    }

    /// Serialize request into compact JSON (without trailing newline).
    pub fn to_json(&self) -> String {
        let mut obj = BTreeMap::new();
        obj.insert(
            "command".to_owned(),
            IpcValue::Array(self.command.to_command_array()),
        );
        if let Some(id) = self.request_id {
            if let Ok(signed) = i64::try_from(id) {
                obj.insert("request_id".to_owned(), IpcValue::Int(signed));
            }
        }
        IpcValue::Object(obj).to_json()
    }

    /// Serialize request as a newline-terminated JSON-RPC line.
    pub fn to_json_line(&self) -> String {
        let mut line = self.to_json();
        line.push('\n');
        line
    }
}

/// Outgoing MPV-compatible JSON-RPC response line.
#[derive(Debug, Clone, PartialEq)]
pub struct IpcResponse {
    pub request_id: Option<u64>,
    pub error: String,
    pub data: Option<IpcValue>,
}

impl IpcResponse {
    pub fn ok(request_id: Option<u64>, data: IpcValue) -> Self {
        Self {
            request_id,
            error: "success".to_owned(),
            data: Some(data),
        }
    }

    pub fn ok_empty(request_id: Option<u64>) -> Self {
        Self {
            request_id,
            error: "success".to_owned(),
            data: None,
        }
    }

    /// Construct an error response, automatically redacting sensitive URLs/magnets.
    pub fn err(request_id: Option<u64>, message: impl AsRef<str>) -> Self {
        Self {
            request_id,
            error: redact_sensitive(message.as_ref()),
            data: None,
        }
    }

    pub fn is_ok(&self) -> bool {
        self.error == "success"
    }

    pub fn to_json(&self) -> String {
        let mut obj = BTreeMap::new();
        if let Some(data) = &self.data {
            obj.insert("data".to_owned(), data.clone());
        }
        obj.insert(
            "error".to_owned(),
            IpcValue::String(redact_sensitive(&self.error)),
        );
        if let Some(id) = self.request_id {
            if let Ok(signed) = i64::try_from(id) {
                obj.insert("request_id".to_owned(), IpcValue::Int(signed));
            }
        }
        IpcValue::Object(obj).to_json()
    }

    pub fn to_json_line(&self) -> String {
        let mut line = self.to_json();
        line.push('\n');
        line
    }

    pub fn parse_line(line: &str) -> Result<Self, IpcError> {
        let value = IpcValue::parse_json(line.trim())?;
        let IpcValue::Object(mut map) = value else {
            return Err(IpcError::InvalidRequest(
                "response must be a JSON object".into(),
            ));
        };
        let error = match map.remove("error") {
            Some(IpcValue::String(s)) => s,
            _ => {
                return Err(IpcError::InvalidRequest(
                    "response missing string 'error' field".into(),
                ));
            }
        };
        let request_id = match map.remove("request_id") {
            None | Some(IpcValue::Null) => None,
            Some(IpcValue::Int(n)) if n >= 0 => Some(n as u64),
            _ => {
                return Err(IpcError::InvalidRequest(
                    "invalid response request_id".into(),
                ));
            }
        };
        let data = map.remove("data");
        Ok(Self {
            request_id,
            error,
            data,
        })
    }
}

/// Protocol parse/validation errors. All error strings redact sensitive tokens.
#[derive(Clone, PartialEq, Eq)]
pub enum IpcError {
    LineTooLong { bytes: usize, max_bytes: usize },
    DepthLimitExceeded,
    InvalidJson(String),
    InvalidRequest(String),
    UnknownCommand(String),
    InvalidArguments(String),
}

impl fmt::Display for IpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LineTooLong { bytes, max_bytes } => {
                write!(
                    f,
                    "IPC line exceeds max length ({bytes} > {max_bytes} bytes)"
                )
            }
            Self::DepthLimitExceeded => f.write_str("JSON nesting depth limit exceeded"),
            Self::InvalidJson(msg) => write!(f, "invalid JSON: {}", redact_sensitive(msg)),
            Self::InvalidRequest(msg) => {
                write!(f, "invalid IPC request: {}", redact_sensitive(msg))
            }
            Self::UnknownCommand(cmd) => {
                write!(f, "unknown IPC command: {}", redact_sensitive(cmd))
            }
            Self::InvalidArguments(msg) => {
                write!(f, "invalid command arguments: {}", redact_sensitive(msg))
            }
        }
    }
}

impl fmt::Debug for IpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_string())
    }
}

impl std::error::Error for IpcError {}

/// Redact magnet links, full remote URLs, and inline credentials so they never
/// appear in IPC logs, error payloads, or `Debug` output.
pub fn redact_sensitive(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;

    while !rest.is_empty() {
        if let Some((tag, consumed)) = match_sensitive_prefix(rest) {
            out.push_str(tag);
            rest = &rest[consumed..];
            continue;
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    out
}

fn match_sensitive_prefix(s: &str) -> Option<(&'static str, usize)> {
    const MAGNET_PREFIX: &str = "magnet:?";
    if starts_with_ascii_ci(s, MAGNET_PREFIX) {
        return Some(("[REDACTED_MAGNET]", scan_token_end(s)));
    }
    const URL_SCHEMES: &[&str] = &[
        "http://",
        "https://",
        "rtsp://",
        "rtsps://",
        "rtmp://",
        "rtmps://",
        "smb://",
        "ftp://",
        "ftps://",
        "webdav://",
        "webdavs://",
        "ws://",
        "wss://",
    ];
    for scheme in URL_SCHEMES {
        if starts_with_ascii_ci(s, scheme) {
            return Some(("[REDACTED_URL]", scan_token_end(s)));
        }
    }
    const SECRET_KEYS: &[&str] = &[
        "password=",
        "passwd=",
        "token=",
        "api_key=",
        "apikey=",
        "secret=",
    ];
    for key in SECRET_KEYS {
        if starts_with_ascii_ci(s, key) {
            return Some(("[REDACTED_CREDENTIAL]", scan_token_end(s)));
        }
    }
    None
}

fn starts_with_ascii_ci(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len()
        && s.as_bytes()[..prefix.len()]
            .iter()
            .zip(prefix.as_bytes())
            .all(|(a, b)| a.to_ascii_lowercase() == *b)
}

fn scan_token_end(s: &str) -> usize {
    for (idx, ch) in s.char_indices() {
        if ch.is_whitespace() || matches!(ch, '"' | '\'' | ')' | ']' | '}' | ',' | ';' | '<' | '>')
        {
            return idx;
        }
    }
    s.len()
}

fn parse_command_array(arr: &[IpcValue]) -> Result<IpcCommand, IpcError> {
    let Some(IpcValue::String(raw_name)) = arr.first() else {
        return Err(IpcError::InvalidRequest(
            "command array must start with a string name".into(),
        ));
    };
    let name = raw_name.trim().to_ascii_lowercase();
    let args = &arr[1..];
    match name.as_str() {
        "get_property" | "get-property" => {
            let prop = require_str(args, 0, "get_property requires property name")?;
            Ok(IpcCommand::GetProperty {
                name: prop.to_owned(),
            })
        }
        "set_property" | "set-property" => {
            let prop = require_str(args, 0, "set_property requires property name")?;
            let val = args
                .get(1)
                .ok_or_else(|| IpcError::InvalidArguments("set_property requires value".into()))?;
            Ok(IpcCommand::SetProperty {
                name: prop.to_owned(),
                value: val.clone(),
            })
        }
        "play" => Ok(IpcCommand::Play),
        "pause" => Ok(IpcCommand::Pause),
        "toggle-pause" | "toggle_pause" => Ok(IpcCommand::TogglePause),
        "cycle" => {
            let target = require_str(args, 0, "cycle requires target property")?;
            match target.to_ascii_lowercase().as_str() {
                "pause" => Ok(IpcCommand::TogglePause),
                "renderer" => Ok(IpcCommand::CycleRenderer { target: None }),
                "scaler" => Ok(IpcCommand::CycleScaler { target: None }),
                other => Err(IpcError::UnknownCommand(format!("cycle {other}"))),
            }
        }
        "seek" => {
            let seconds = require_finite_f64(args, 0, "seek requires finite numeric seconds")?;
            let relative = match args.get(1) {
                None => true,
                Some(IpcValue::String(mode)) => match mode.to_ascii_lowercase().as_str() {
                    "relative" | "rel" => true,
                    "absolute" | "abs" => false,
                    _ => {
                        return Err(IpcError::InvalidArguments(
                            "seek mode must be 'relative' or 'absolute'".into(),
                        ));
                    }
                },
                Some(_) => {
                    return Err(IpcError::InvalidArguments(
                        "seek mode must be a string".into(),
                    ));
                }
            };
            Ok(IpcCommand::Seek { seconds, relative })
        }
        "frame-step" | "frame_step" => Ok(IpcCommand::FrameStep { backward: false }),
        "frame-back-step" | "frame_back_step" => Ok(IpcCommand::FrameStep { backward: true }),
        "ab-loop" | "ab_loop" => {
            if args.is_empty() {
                Ok(IpcCommand::AbLoop {
                    start: None,
                    end: None,
                    clear: false,
                })
            } else if args.len() == 1
                && args[0]
                    .as_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case("clear"))
            {
                Ok(IpcCommand::AbLoop {
                    start: None,
                    end: None,
                    clear: true,
                })
            } else if args.len() == 2 {
                let start = require_finite_f64(args, 0, "ab-loop start must be a finite number")?;
                let end = require_finite_f64(args, 1, "ab-loop end must be a finite number")?;
                if start < 0.0 || end <= start {
                    return Err(IpcError::InvalidArguments(
                        "ab-loop requires 0 <= start < end".into(),
                    ));
                }
                Ok(IpcCommand::AbLoop {
                    start: Some(start),
                    end: Some(end),
                    clear: false,
                })
            } else {
                Err(IpcError::InvalidArguments(
                    "ab-loop expects 0 args, 'clear', or (start, end)".into(),
                ))
            }
        }
        "cycle-renderer" | "cycle_renderer" => {
            let target = optional_str(args, 0, "cycle-renderer target must be a string")?;
            Ok(IpcCommand::CycleRenderer { target })
        }
        "cycle-scaler" | "cycle_scaler" => {
            let target = optional_str(args, 0, "cycle-scaler target must be a string")?;
            Ok(IpcCommand::CycleScaler { target })
        }
        "set-eq" | "set_eq" => {
            let parameter = require_str(args, 0, "set-eq requires parameter name")?;
            let value = require_finite_f64(args, 1, "set-eq requires finite numeric value")?;
            Ok(IpcCommand::SetEq {
                parameter: parameter.to_owned(),
                value,
            })
        }
        "set-audio-delay" | "set_audio_delay" => {
            let seconds =
                require_finite_f64(args, 0, "set-audio-delay requires finite seconds value")?;
            Ok(IpcCommand::SetAudioDelay { seconds })
        }
        "screenshot" => {
            let mode = match args.first() {
                None => ScreenshotMode::Rendered,
                Some(IpcValue::String(m)) => match m.to_ascii_lowercase().as_str() {
                    "source" | "video" => ScreenshotMode::Source,
                    "rendered" | "window" | "subtitles" => ScreenshotMode::Rendered,
                    _ => {
                        return Err(IpcError::InvalidArguments(
                            "screenshot mode must be 'source'/'video' or 'rendered'/'window'"
                                .into(),
                        ));
                    }
                },
                Some(_) => {
                    return Err(IpcError::InvalidArguments(
                        "screenshot mode must be a string".into(),
                    ));
                }
            };
            Ok(IpcCommand::Screenshot { mode })
        }
        "loadfile" | "load-file" => {
            let target = require_str(args, 0, "loadfile requires target path or URI")?;
            if target.trim().is_empty() {
                return Err(IpcError::InvalidArguments(
                    "loadfile target cannot be empty".into(),
                ));
            }
            let mode = match args.get(1) {
                None => LoadFileMode::Replace,
                Some(IpcValue::String(m)) => match m.to_ascii_lowercase().as_str() {
                    "replace" => LoadFileMode::Replace,
                    "append" => LoadFileMode::Append,
                    "append-play" => LoadFileMode::AppendPlay,
                    _ => {
                        return Err(IpcError::InvalidArguments(
                            "loadfile mode must be replace/append/append-play".into(),
                        ));
                    }
                },
                Some(_) => {
                    return Err(IpcError::InvalidArguments(
                        "loadfile mode must be a string".into(),
                    ));
                }
            };
            Ok(IpcCommand::LoadFile {
                target: target.to_owned(),
                mode,
            })
        }
        "quit" => {
            let code = match args.first() {
                None => 0,
                Some(IpcValue::Int(n)) => i32::try_from(*n)
                    .map_err(|_| IpcError::InvalidArguments("quit code out of i32 range".into()))?,
                Some(_) => {
                    return Err(IpcError::InvalidArguments(
                        "quit exit code must be an integer".into(),
                    ));
                }
            };
            Ok(IpcCommand::Quit { code })
        }
        "get-stats" | "get_stats" => Ok(IpcCommand::GetStats),
        other => Err(IpcError::UnknownCommand(other.to_owned())),
    }
}

fn require_str<'a>(args: &'a [IpcValue], idx: usize, err: &str) -> Result<&'a str, IpcError> {
    args.get(idx)
        .and_then(IpcValue::as_str)
        .ok_or_else(|| IpcError::InvalidArguments(err.to_owned()))
}

fn optional_str(args: &[IpcValue], idx: usize, err: &str) -> Result<Option<String>, IpcError> {
    match args.get(idx) {
        None | Some(IpcValue::Null) => Ok(None),
        Some(IpcValue::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(IpcError::InvalidArguments(err.to_owned())),
    }
}

fn require_finite_f64(args: &[IpcValue], idx: usize, err: &str) -> Result<f64, IpcError> {
    let val = args
        .get(idx)
        .and_then(IpcValue::as_f64)
        .ok_or_else(|| IpcError::InvalidArguments(err.to_owned()))?;
    if !val.is_finite() {
        return Err(IpcError::InvalidArguments(err.to_owned()));
    }
    Ok(val)
}

fn write_json_string(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

struct JsonParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn parse_value(&mut self, depth: usize) -> Result<IpcValue, IpcError> {
        if depth > MAX_JSON_DEPTH {
            return Err(IpcError::DepthLimitExceeded);
        }
        self.skip_ws();
        let Some(b) = self.peek() else {
            return Err(IpcError::InvalidJson("unexpected end of JSON".into()));
        };
        match b {
            b'n' => self.parse_literal("null", IpcValue::Null),
            b't' => self.parse_literal("true", IpcValue::Bool(true)),
            b'f' => self.parse_literal("false", IpcValue::Bool(false)),
            b'"' => self.parse_string().map(IpcValue::String),
            b'[' => self.parse_array(depth + 1),
            b'{' => self.parse_object(depth + 1),
            b'-' | b'0'..=b'9' => self.parse_number(),
            _ => Err(IpcError::InvalidJson(format!(
                "unexpected byte at offset {}",
                self.pos
            ))),
        }
    }

    fn parse_literal(&mut self, lit: &str, value: IpcValue) -> Result<IpcValue, IpcError> {
        if self.src[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(value)
        } else {
            Err(IpcError::InvalidJson(format!(
                "expected '{lit}' at offset {}",
                self.pos
            )))
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<IpcValue, IpcError> {
        if depth > MAX_JSON_DEPTH {
            return Err(IpcError::DepthLimitExceeded);
        }
        self.pos += 1; // '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(IpcValue::Array(items));
        }
        loop {
            items.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(IpcValue::Array(items));
                }
                _ => {
                    return Err(IpcError::InvalidJson(format!(
                        "expected ',' or ']' in array at offset {}",
                        self.pos
                    )));
                }
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<IpcValue, IpcError> {
        if depth > MAX_JSON_DEPTH {
            return Err(IpcError::DepthLimitExceeded);
        }
        self.pos += 1; // '{'
        let mut map = BTreeMap::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(IpcValue::Object(map));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(IpcError::InvalidJson(format!(
                    "expected object string key at offset {}",
                    self.pos
                )));
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(IpcError::InvalidJson(format!(
                    "expected ':' after key at offset {}",
                    self.pos
                )));
            }
            self.pos += 1;
            let value = self.parse_value(depth)?;
            map.insert(key, value);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(IpcValue::Object(map));
                }
                _ => {
                    return Err(IpcError::InvalidJson(format!(
                        "expected ',' or '}}' in object at offset {}",
                        self.pos
                    )));
                }
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, IpcError> {
        self.pos += 1; // opening '"'
        let mut out = String::new();
        while !self.is_eof() {
            let ch = self.src[self.pos..].chars().next().unwrap();
            self.pos += ch.len_utf8();
            match ch {
                '"' => return Ok(out),
                '\\' => {
                    let Some(esc) = self.src[self.pos..].chars().next() else {
                        return Err(IpcError::InvalidJson("unterminated escape sequence".into()));
                    };
                    self.pos += esc.len_utf8();
                    match esc {
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        '/' => out.push('/'),
                        'b' => out.push('\x08'),
                        'f' => out.push('\x0c'),
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        'u' => {
                            let code = self.parse_hex4()?;
                            if (0xD800..=0xDBFF).contains(&code) {
                                // High surrogate: require matching low surrogate.
                                if !self.src[self.pos..].starts_with("\\u") {
                                    return Err(IpcError::InvalidJson(
                                        "unpaired UTF-16 high surrogate".into(),
                                    ));
                                }
                                self.pos += 2;
                                let low = self.parse_hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&low) {
                                    return Err(IpcError::InvalidJson(
                                        "invalid UTF-16 low surrogate".into(),
                                    ));
                                }
                                let combined = 0x1_0000
                                    + ((u32::from(code) - 0xD800) << 10)
                                    + (u32::from(low) - 0xDC00);
                                let decoded = char::from_u32(combined).ok_or_else(|| {
                                    IpcError::InvalidJson("invalid unicode scalar".into())
                                })?;
                                out.push(decoded);
                            } else if (0xDC00..=0xDFFF).contains(&code) {
                                return Err(IpcError::InvalidJson(
                                    "unexpected UTF-16 low surrogate".into(),
                                ));
                            } else {
                                let decoded = char::from_u32(u32::from(code)).ok_or_else(|| {
                                    IpcError::InvalidJson("invalid unicode scalar".into())
                                })?;
                                out.push(decoded);
                            }
                        }
                        _ => {
                            return Err(IpcError::InvalidJson(format!(
                                "invalid string escape at offset {}",
                                self.pos
                            )));
                        }
                    }
                }
                c if (c as u32) < 0x20 => {
                    return Err(IpcError::InvalidJson(
                        "unescaped control character in JSON string".into(),
                    ));
                }
                c => out.push(c),
            }
        }
        Err(IpcError::InvalidJson("unterminated JSON string".into()))
    }

    fn parse_hex4(&mut self) -> Result<u16, IpcError> {
        if self.pos + 4 > self.bytes.len() {
            return Err(IpcError::InvalidJson("truncated \\u escape".into()));
        }
        let hex = &self.src[self.pos..self.pos + 4];
        self.pos += 4;
        u16::from_str_radix(hex, 16)
            .map_err(|_| IpcError::InvalidJson("invalid hex digits in \\u escape".into()))
    }

    fn parse_number(&mut self) -> Result<IpcValue, IpcError> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err(IpcError::InvalidJson("leading zero in JSON number".into()));
                }
            }
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => {
                return Err(IpcError::InvalidJson("invalid JSON number".into()));
            }
        }

        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(IpcError::InvalidJson(
                    "missing digits after decimal point".into(),
                ));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(IpcError::InvalidJson("missing exponent digits".into()));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }

        let token = &self.src[start..self.pos];
        if !is_float {
            if let Ok(int_val) = token.parse::<i64>() {
                return Ok(IpcValue::Int(int_val));
            }
        }
        let float_val = token
            .parse::<f64>()
            .map_err(|_| IpcError::InvalidJson("number parse error".into()))?;
        if !float_val.is_finite() {
            return Err(IpcError::InvalidJson("number overflows f64".into()));
        }
        Ok(IpcValue::Float(float_val))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_mpv_compatible_commands_and_round_trips() {
        let req = IpcRequest::parse_line(r#"{"command":["get_property","pause"],"request_id":7}"#)
            .unwrap();
        assert_eq!(req.request_id, Some(7));
        assert_eq!(
            req.command,
            IpcCommand::GetProperty {
                name: "pause".into()
            }
        );

        let set_req =
            IpcRequest::parse_line(r#"{"command":["set_property","volume",85],"request_id":8}"#)
                .unwrap();
        assert_eq!(
            set_req.command,
            IpcCommand::SetProperty {
                name: "volume".into(),
                value: IpcValue::Int(85),
            }
        );

        let seek_req =
            IpcRequest::parse_line(r#"{"command":["seek",12.5,"absolute"],"request_id":9}"#)
                .unwrap();
        assert_eq!(
            seek_req.command,
            IpcCommand::Seek {
                seconds: 12.5,
                relative: false,
            }
        );

        let eq_req = IpcRequest::parse_line(r#"{"command":["set-eq","contrast",0.25]}"#).unwrap();
        assert_eq!(
            eq_req.command,
            IpcCommand::SetEq {
                parameter: "contrast".into(),
                value: 0.25,
            }
        );

        let delay_req = IpcRequest::parse_line(r#"{"command":["set-audio-delay",-0.05]}"#).unwrap();
        assert_eq!(
            delay_req.command,
            IpcCommand::SetAudioDelay { seconds: -0.05 }
        );

        let renderer_req =
            IpcRequest::parse_line(r#"{"command":["cycle-renderer","wgpu-hdr"]}"#).unwrap();
        assert_eq!(
            renderer_req.command,
            IpcCommand::CycleRenderer {
                target: Some("wgpu-hdr".into()),
            }
        );

        let scaler_req = IpcRequest::parse_line(r#"{"command":["cycle-scaler"]}"#).unwrap();
        assert_eq!(scaler_req.command, IpcCommand::CycleScaler { target: None });

        let ab_req = IpcRequest::parse_line(r#"{"command":["ab-loop",10.0,25.5]}"#).unwrap();
        assert_eq!(
            ab_req.command,
            IpcCommand::AbLoop {
                start: Some(10.0),
                end: Some(25.5),
                clear: false,
            }
        );

        let shot_req = IpcRequest::parse_line(r#"{"command":["screenshot","source"]}"#).unwrap();
        assert_eq!(
            shot_req.command,
            IpcCommand::Screenshot {
                mode: ScreenshotMode::Source,
            }
        );

        let stats_req =
            IpcRequest::parse_line(r#"{"command":["get-stats"],"request_id":42}"#).unwrap();
        assert_eq!(stats_req.command, IpcCommand::GetStats);
        let serialized = stats_req.to_json_line();
        assert_eq!(IpcRequest::parse_line(&serialized).unwrap(), stats_req);

        let resp = IpcResponse::ok(Some(42), IpcValue::Bool(true));
        let resp_line = resp.to_json_line();
        assert!(resp_line.ends_with('\n'));
        assert_eq!(IpcResponse::parse_line(&resp_line).unwrap(), resp);
    }

    #[test]
    fn rejects_malformed_oversized_and_deeply_nested_json() {
        let oversized = format!(
            r#"{{"command":["loadfile","{}"]}}"#,
            "a".repeat(MAX_IPC_LINE_BYTES + 16)
        );
        assert!(matches!(
            IpcRequest::parse_line(&oversized),
            Err(IpcError::LineTooLong { .. })
        ));

        let deep = format!(
            "{}1{}",
            "[".repeat(MAX_JSON_DEPTH + 4),
            "]".repeat(MAX_JSON_DEPTH + 4)
        );
        assert_eq!(
            IpcValue::parse_json(&deep),
            Err(IpcError::DepthLimitExceeded)
        );

        assert!(matches!(
            IpcRequest::parse_line("{bad json"),
            Err(IpcError::InvalidJson(_))
        ));
        assert!(matches!(
            IpcRequest::parse_line(r#"{"command":["play"]} trailing"#),
            Err(IpcError::InvalidJson(_))
        ));
        assert!(matches!(
            IpcRequest::parse_line(r#"{"command":["drop-table"]}"#),
            Err(IpcError::UnknownCommand(_))
        ));
    }

    #[test]
    fn redacts_urls_magnets_and_credentials_in_errors_and_debug() {
        let magnet = "magnet:?xt=urn:btih:0123456789abcdef&tr=https://tracker.example/announce";
        let secret_url =
            "https://user:supersecret@stream.example.com/private/video.m3u8?token=abc123";

        let req =
            IpcRequest::parse_line(&format!(r#"{{"command":["loadfile","{magnet}"]}}"#)).unwrap();
        let debug_out = format!("{req:?}");
        assert!(!debug_out.contains("btih"));
        assert!(!debug_out.contains("tracker.example"));
        assert!(debug_out.contains("[REDACTED_MAGNET]"));

        let err_resp = IpcResponse::err(
            Some(1),
            format!("failed to open {secret_url} with password=mysecret"),
        );
        let json = err_resp.to_json();
        assert!(!json.contains("supersecret"));
        assert!(!json.contains("stream.example.com"));
        assert!(!json.contains("mysecret"));
        assert!(json.contains("[REDACTED_URL]"));
        assert!(json.contains("[REDACTED_CREDENTIAL]"));

        let unknown =
            IpcRequest::parse_line(&format!(r#"{{"command":["{secret_url}"]}}"#)).unwrap_err();
        let err_text = format!("{unknown} {unknown:?}");
        assert!(!err_text.contains("supersecret"));
        assert!(!err_text.contains("stream.example.com"));
    }

    #[test]
    fn parses_unicode_escapes_and_surrogate_pairs() {
        let val = IpcValue::parse_json(r#""Hello \u0041 \uD83D\uDE00""#).unwrap();
        assert_eq!(val, IpcValue::String("Hello A \u{1F600}".into()));
        assert!(IpcValue::parse_json(r#""\uD800""#).is_err());
    }
}

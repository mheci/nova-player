//! MPV-style conditional auto-profile engine with pure-Rust INI parser & serializer.
//!
//! Evaluates media metadata (`MediaContext`) against prioritized boolean/comparison
//! rules (`ProfileCondition`) and merges matching `ProfileAction` overrides for
//! renderer, scaler, dither, deband, tone-map, audio output mode, downmix,
//! EQ preset, and display-sync mode.

use std::fmt;

const MAX_PROFILE_TEXT_BYTES: usize = 256 * 1024;
const MAX_EXPR_DEPTH: usize = 32;

/// Media properties inspected when selecting auto-profiles.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaContext {
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub is_hdr: bool,
    pub bit_depth: u8,
    pub codec: String,
    pub audio_channels: u8,
    pub file_ext: String,
    pub is_network: bool,
    pub on_battery: bool,
}

impl Default for MediaContext {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            fps: 24.0,
            is_hdr: false,
            bit_depth: 8,
            codec: String::new(),
            audio_channels: 2,
            file_ext: String::new(),
            is_network: false,
            on_battery: false,
        }
    }
}

/// Numeric comparison operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl CmpOp {
    fn as_str(self) -> &'static str {
        match self {
            Self::Eq => "==",
            Self::Ne => "!=",
            Self::Lt => "<",
            Self::Le => "<=",
            Self::Gt => ">",
            Self::Ge => ">=",
        }
    }

    fn eval_u32(self, lhs: u32, rhs: u32) -> bool {
        match self {
            Self::Eq => lhs == rhs,
            Self::Ne => lhs != rhs,
            Self::Lt => lhs < rhs,
            Self::Le => lhs <= rhs,
            Self::Gt => lhs > rhs,
            Self::Ge => lhs >= rhs,
        }
    }

    fn eval_f64(self, lhs: f64, rhs: f64) -> bool {
        if !lhs.is_finite() || !rhs.is_finite() {
            return false;
        }
        const EPS: f64 = 1e-6;
        match self {
            Self::Eq => (lhs - rhs).abs() <= EPS,
            Self::Ne => (lhs - rhs).abs() > EPS,
            Self::Lt => lhs < rhs - EPS,
            Self::Le => lhs <= rhs + EPS,
            Self::Gt => lhs > rhs + EPS,
            Self::Ge => lhs >= rhs - EPS,
        }
    }
}

/// String comparison operator (ASCII case-insensitive).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StrCmpOp {
    Eq,
    Ne,
    Contains,
}

impl StrCmpOp {
    fn as_str(self) -> &'static str {
        match self {
            Self::Eq => "==",
            Self::Ne => "!=",
            Self::Contains => "~=",
        }
    }

    fn eval(self, lhs: &str, rhs: &str) -> bool {
        let lhs_norm = lhs.trim().trim_start_matches('.').to_ascii_lowercase();
        let rhs_norm = rhs.trim().trim_start_matches('.').to_ascii_lowercase();
        match self {
            Self::Eq => lhs_norm == rhs_norm,
            Self::Ne => lhs_norm != rhs_norm,
            Self::Contains => lhs_norm.contains(&rhs_norm),
        }
    }
}

/// Composable predicate evaluated against a [`MediaContext`].
#[derive(Debug, Clone, PartialEq)]
pub enum ProfileCondition {
    Always,
    All(Vec<ProfileCondition>),
    Any(Vec<ProfileCondition>),
    Not(Box<ProfileCondition>),
    Width(CmpOp, u32),
    Height(CmpOp, u32),
    Fps(CmpOp, f64),
    IsHdr(bool),
    BitDepth(CmpOp, u8),
    Codec(StrCmpOp, String),
    AudioChannels(CmpOp, u8),
    FileExt(StrCmpOp, String),
    IsNetwork(bool),
    OnBattery(bool),
}

impl ProfileCondition {
    pub fn matches(&self, ctx: &MediaContext) -> bool {
        match self {
            Self::Always => true,
            Self::All(items) => items.iter().all(|c| c.matches(ctx)),
            Self::Any(items) => items.iter().any(|c| c.matches(ctx)),
            Self::Not(inner) => !inner.matches(ctx),
            Self::Width(op, v) => op.eval_u32(ctx.width, *v),
            Self::Height(op, v) => op.eval_u32(ctx.height, *v),
            Self::Fps(op, v) => op.eval_f64(ctx.fps, *v),
            Self::IsHdr(expected) => ctx.is_hdr == *expected,
            Self::BitDepth(op, v) => op.eval_u32(u32::from(ctx.bit_depth), u32::from(*v)),
            Self::Codec(op, v) => op.eval(&ctx.codec, v),
            Self::AudioChannels(op, v) => op.eval_u32(u32::from(ctx.audio_channels), u32::from(*v)),
            Self::FileExt(op, v) => op.eval(&ctx.file_ext, v),
            Self::IsNetwork(expected) => ctx.is_network == *expected,
            Self::OnBattery(expected) => ctx.on_battery == *expected,
        }
    }

    /// Serialize into canonical expression syntax accepted by [`Self::parse`].
    pub fn to_expr(&self) -> String {
        match self {
            Self::Always => "true".to_owned(),
            Self::All(items) => {
                if items.is_empty() {
                    return "true".to_owned();
                }
                items
                    .iter()
                    .map(|c| match c {
                        Self::Any(_) => format!("({})", c.to_expr()),
                        _ => c.to_expr(),
                    })
                    .collect::<Vec<_>>()
                    .join(" && ")
            }
            Self::Any(items) => {
                if items.is_empty() {
                    return "false".to_owned();
                }
                items
                    .iter()
                    .map(|c| match c {
                        Self::All(_) => format!("({})", c.to_expr()),
                        _ => c.to_expr(),
                    })
                    .collect::<Vec<_>>()
                    .join(" || ")
            }
            Self::Not(inner) => match inner.as_ref() {
                Self::All(_) | Self::Any(_) => format!("!({})", inner.to_expr()),
                _ => format!("!({})", inner.to_expr()),
            },
            Self::Width(op, v) => format!("width {} {v}", op.as_str()),
            Self::Height(op, v) => format!("height {} {v}", op.as_str()),
            Self::Fps(op, v) => format!("fps {} {}", op.as_str(), format_f64(*v)),
            Self::IsHdr(v) => format!("is_hdr == {v}"),
            Self::BitDepth(op, v) => format!("bit_depth {} {v}", op.as_str()),
            Self::Codec(op, v) => format!("codec {} \"{}\"", op.as_str(), escape_str(v)),
            Self::AudioChannels(op, v) => format!("audio_channels {} {v}", op.as_str()),
            Self::FileExt(op, v) => format!("file_ext {} \"{}\"", op.as_str(), escape_str(v)),
            Self::IsNetwork(v) => format!("is_network == {v}"),
            Self::OnBattery(v) => format!("on_battery == {v}"),
        }
    }

    /// Parse a condition expression such as `height <= 576 && !is_hdr`.
    pub fn parse(input: &str) -> Result<Self, ProfileParseError> {
        let mut parser = ExprParser::new(input);
        let expr = parser.parse_or(0)?;
        parser.skip_ws();
        if !parser.is_eof() {
            return Err(ProfileParseError::InvalidCondition(format!(
                "unexpected trailing token at byte {}",
                parser.pos
            )));
        }
        Ok(expr)
    }
}

/// A single setting override applied when a profile matches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileAction {
    Renderer(String),
    Scaler(String),
    Dither(String),
    Deband(bool),
    ToneMap(String),
    AudioOutputMode(String),
    Downmix(String),
    EqPreset(String),
    DisplaySync(String),
}

impl ProfileAction {
    fn to_ini_line(&self) -> String {
        match self {
            Self::Renderer(v) => format!("renderer = {v}"),
            Self::Scaler(v) => format!("scaler = {v}"),
            Self::Dither(v) => format!("dither = {v}"),
            Self::Deband(v) => format!("deband = {v}"),
            Self::ToneMap(v) => format!("tone_map = {v}"),
            Self::AudioOutputMode(v) => format!("audio_output = {v}"),
            Self::Downmix(v) => format!("downmix = {v}"),
            Self::EqPreset(v) => format!("eq_preset = {v}"),
            Self::DisplaySync(v) => format!("display_sync = {v}"),
        }
    }

    fn parse_kv(key: &str, value: &str) -> Result<Self, ProfileParseError> {
        let key_norm = key.trim().to_ascii_lowercase();
        let val = value.trim();
        if val.is_empty() {
            return Err(ProfileParseError::InvalidValue {
                key: key_norm,
                detail: "empty value".to_owned(),
            });
        }
        match key_norm.as_str() {
            "renderer" => Ok(Self::Renderer(val.to_owned())),
            "scaler" => Ok(Self::Scaler(val.to_owned())),
            "dither" => Ok(Self::Dither(val.to_owned())),
            "deband" => {
                parse_bool(val)
                    .map(Self::Deband)
                    .ok_or_else(|| ProfileParseError::InvalidValue {
                        key: key_norm,
                        detail: "expected true/false".to_owned(),
                    })
            }
            "tone_map" | "tone-map" => Ok(Self::ToneMap(val.to_owned())),
            "audio_output" | "audio-output" | "audio_output_mode" => {
                Ok(Self::AudioOutputMode(val.to_owned()))
            }
            "downmix" => Ok(Self::Downmix(val.to_owned())),
            "eq_preset" | "eq-preset" => Ok(Self::EqPreset(val.to_owned())),
            "display_sync" | "display-sync" => Ok(Self::DisplaySync(val.to_owned())),
            _ => Err(ProfileParseError::UnknownKey(key_norm)),
        }
    }
}

/// Merged effective overrides computed from all matching profiles.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ResolvedOverrides {
    pub renderer: Option<String>,
    pub scaler: Option<String>,
    pub dither: Option<String>,
    pub deband: Option<bool>,
    pub tone_map: Option<String>,
    pub audio_output_mode: Option<String>,
    pub downmix: Option<String>,
    pub eq_preset: Option<String>,
    pub display_sync: Option<String>,
}

impl ResolvedOverrides {
    pub fn apply(&mut self, action: &ProfileAction) {
        match action {
            ProfileAction::Renderer(v) => self.renderer = Some(v.clone()),
            ProfileAction::Scaler(v) => self.scaler = Some(v.clone()),
            ProfileAction::Dither(v) => self.dither = Some(v.clone()),
            ProfileAction::Deband(v) => self.deband = Some(*v),
            ProfileAction::ToneMap(v) => self.tone_map = Some(v.clone()),
            ProfileAction::AudioOutputMode(v) => self.audio_output_mode = Some(v.clone()),
            ProfileAction::Downmix(v) => self.downmix = Some(v.clone()),
            ProfileAction::EqPreset(v) => self.eq_preset = Some(v.clone()),
            ProfileAction::DisplaySync(v) => self.display_sync = Some(v.clone()),
        }
    }
}

/// Result of evaluating all profiles against a [`MediaContext`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProfileEvaluation {
    pub matched_profiles: Vec<String>,
    pub overrides: ResolvedOverrides,
}

/// A named conditional auto-profile. Higher `priority` values override lower ones.
#[derive(Debug, Clone, PartialEq)]
pub struct AutoProfile {
    pub name: String,
    pub priority: i32,
    pub enabled: bool,
    pub condition: ProfileCondition,
    pub actions: Vec<ProfileAction>,
}

impl AutoProfile {
    pub fn new(
        name: impl Into<String>,
        priority: i32,
        condition: ProfileCondition,
        actions: Vec<ProfileAction>,
    ) -> Self {
        Self {
            name: name.into(),
            priority,
            enabled: true,
            condition,
            actions,
        }
    }
}

/// Parse/validation errors for profile INI files and condition expressions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileParseError {
    InputTooLarge { bytes: usize, max_bytes: usize },
    InvalidHeader { line: usize },
    KeyOutsideSection { line: usize },
    MalformedLine { line: usize },
    UnknownKey(String),
    InvalidValue { key: String, detail: String },
    InvalidCondition(String),
    DepthLimitExceeded,
}

impl fmt::Display for ProfileParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InputTooLarge { bytes, max_bytes } => {
                write!(
                    f,
                    "profile document too large ({bytes} > {max_bytes} bytes)"
                )
            }
            Self::InvalidHeader { line } => {
                write!(f, "invalid profile section header on line {line}")
            }
            Self::KeyOutsideSection { line } => {
                write!(f, "key outside profile section on line {line}")
            }
            Self::MalformedLine { line } => write!(f, "malformed key=value line on line {line}"),
            Self::UnknownKey(k) => write!(f, "unknown profile key: {k}"),
            Self::InvalidValue { key, detail } => write!(f, "invalid value for {key}: {detail}"),
            Self::InvalidCondition(msg) => write!(f, "invalid profile condition: {msg}"),
            Self::DepthLimitExceeded => f.write_str("condition nesting depth exceeded"),
        }
    }
}

impl std::error::Error for ProfileParseError {}

/// Conditional auto-profile engine with built-in high-quality presets.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AutoProfileEngine {
    profiles: Vec<AutoProfile>,
}

impl AutoProfileEngine {
    /// Create an empty profile engine.
    pub fn new() -> Self {
        Self {
            profiles: Vec::new(),
        }
    }

    /// Create an engine preloaded with the 5 built-in Nova presets:
    /// `hdr-cinema`, `sd-upscale-hq`, `anime-sharp`, `battery-saver`,
    /// and `surround-downmix`.
    pub fn with_builtins() -> Self {
        Self {
            profiles: builtin_profiles(),
        }
    }

    pub fn profiles(&self) -> &[AutoProfile] {
        &self.profiles
    }

    /// Add or replace a profile by name.
    pub fn upsert_profile(&mut self, profile: AutoProfile) {
        if let Some(existing) = self.profiles.iter_mut().find(|p| p.name == profile.name) {
            *existing = profile;
        } else {
            self.profiles.push(profile);
        }
    }

    pub fn remove_profile(&mut self, name: &str) -> bool {
        let before = self.profiles.len();
        self.profiles.retain(|p| p.name != name);
        self.profiles.len() != before
    }

    pub fn set_enabled(&mut self, name: &str, enabled: bool) -> bool {
        if let Some(profile) = self.profiles.iter_mut().find(|p| p.name == name) {
            profile.enabled = enabled;
            true
        } else {
            false
        }
    }

    /// Return all enabled profiles matching `ctx`, ordered from lowest to highest
    /// priority (ties preserve insertion order).
    pub fn matching_profiles(&self, ctx: &MediaContext) -> Vec<&AutoProfile> {
        let mut indexed: Vec<(usize, &AutoProfile)> = self
            .profiles
            .iter()
            .enumerate()
            .filter(|(_, p)| p.enabled && p.condition.matches(ctx))
            .collect();
        indexed.sort_by_key(|(idx, p)| (p.priority, *idx));
        indexed.into_iter().map(|(_, p)| p).collect()
    }

    /// Evaluate matching profiles and merge their overrides in priority order.
    pub fn evaluate(&self, ctx: &MediaContext) -> ProfileEvaluation {
        let mut eval = ProfileEvaluation::default();
        for profile in self.matching_profiles(ctx) {
            eval.matched_profiles.push(profile.name.clone());
            for action in &profile.actions {
                eval.overrides.apply(action);
            }
        }
        eval
    }

    /// Serialize all profiles into clean INI-style text.
    pub fn to_ini(&self) -> String {
        let mut out = String::new();
        for (idx, profile) in self.profiles.iter().enumerate() {
            if idx > 0 {
                out.push('\n');
            }
            out.push_str(&format!("[profile:{}]\n", profile.name));
            out.push_str(&format!("priority = {}\n", profile.priority));
            out.push_str(&format!("enabled = {}\n", profile.enabled));
            out.push_str(&format!("cond = {}\n", profile.condition.to_expr()));
            for action in &profile.actions {
                out.push_str(&action.to_ini_line());
                out.push('\n');
            }
        }
        out
    }

    /// Parse profiles from INI-style text.
    pub fn from_ini(text: &str) -> Result<Self, ProfileParseError> {
        if text.len() > MAX_PROFILE_TEXT_BYTES {
            return Err(ProfileParseError::InputTooLarge {
                bytes: text.len(),
                max_bytes: MAX_PROFILE_TEXT_BYTES,
            });
        }
        let mut engine = Self::new();
        let mut current: Option<AutoProfile> = None;

        for (zero_idx, raw_line) in text.lines().enumerate() {
            let line_no = zero_idx + 1;
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                if let Some(done) = current.take() {
                    engine.upsert_profile(done);
                }
                let inner = line[1..line.len() - 1].trim();
                let name = inner.strip_prefix("profile:").unwrap_or(inner).trim();
                if name.is_empty()
                    || !name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                {
                    return Err(ProfileParseError::InvalidHeader { line: line_no });
                }
                current = Some(AutoProfile {
                    name: name.to_owned(),
                    priority: 0,
                    enabled: true,
                    condition: ProfileCondition::Always,
                    actions: Vec::new(),
                });
                continue;
            }

            let Some(profile) = current.as_mut() else {
                return Err(ProfileParseError::KeyOutsideSection { line: line_no });
            };
            let Some((key, value)) = line.split_once('=') else {
                return Err(ProfileParseError::MalformedLine { line: line_no });
            };
            let key_trimmed = key.trim().to_ascii_lowercase();
            let val_trimmed = value.trim();
            match key_trimmed.as_str() {
                "priority" => {
                    profile.priority = val_trimmed.parse::<i32>().map_err(|_| {
                        ProfileParseError::InvalidValue {
                            key: key_trimmed,
                            detail: "expected integer".to_owned(),
                        }
                    })?;
                }
                "enabled" => {
                    profile.enabled =
                        parse_bool(val_trimmed).ok_or_else(|| ProfileParseError::InvalidValue {
                            key: key_trimmed,
                            detail: "expected true/false".to_owned(),
                        })?;
                }
                "cond" | "profile-cond" | "condition" => {
                    profile.condition = ProfileCondition::parse(val_trimmed)?;
                }
                _ => {
                    profile
                        .actions
                        .push(ProfileAction::parse_kv(&key_trimmed, val_trimmed)?);
                }
            }
        }

        if let Some(done) = current {
            engine.upsert_profile(done);
        }
        Ok(engine)
    }
}

/// Built-in high-quality auto-profile presets.
pub fn builtin_profiles() -> Vec<AutoProfile> {
    vec![
        AutoProfile::new(
            "hdr-cinema",
            60,
            ProfileCondition::IsHdr(true),
            vec![
                ProfileAction::Renderer("wgpu-hdr".into()),
                ProfileAction::ToneMap("bt2390".into()),
                ProfileAction::Dither("ordered".into()),
                ProfileAction::DisplaySync("display-resample".into()),
            ],
        ),
        AutoProfile::new(
            "sd-upscale-hq",
            40,
            ProfileCondition::All(vec![
                ProfileCondition::Height(CmpOp::Gt, 0),
                ProfileCondition::Height(CmpOp::Le, 576),
            ]),
            vec![
                ProfileAction::Scaler("ewa-lanczos".into()),
                ProfileAction::Deband(true),
                ProfileAction::Dither("ordered".into()),
            ],
        ),
        AutoProfile::new(
            "anime-sharp",
            50,
            ProfileCondition::All(vec![
                ProfileCondition::IsHdr(false),
                ProfileCondition::BitDepth(CmpOp::Ge, 10),
                ProfileCondition::FileExt(StrCmpOp::Eq, "mkv".into()),
            ]),
            vec![
                ProfileAction::Scaler("ewa-lanczos-sharp".into()),
                ProfileAction::Deband(true),
                ProfileAction::Dither("error-diffusion".into()),
            ],
        ),
        AutoProfile::new(
            "surround-downmix",
            30,
            ProfileCondition::AudioChannels(CmpOp::Ge, 6),
            vec![
                ProfileAction::AudioOutputMode("wasapi-shared".into()),
                ProfileAction::Downmix("stereo-itu-bs775".into()),
                ProfileAction::EqPreset("cinema".into()),
            ],
        ),
        AutoProfile::new(
            "battery-saver",
            100,
            ProfileCondition::OnBattery(true),
            vec![
                ProfileAction::Renderer("wgpu-fast".into()),
                ProfileAction::Scaler("bilinear".into()),
                ProfileAction::Deband(false),
                ProfileAction::Dither("none".into()),
                ProfileAction::DisplaySync("audio".into()),
            ],
        ),
    ]
}

fn parse_bool(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" => Some(true),
        "false" | "no" | "off" | "0" => Some(false),
        _ => None,
    }
}

fn escape_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

fn format_f64(v: f64) -> String {
    if (v.fract()).abs() < 1e-9 {
        format!("{v:.1}")
    } else {
        let s = format!("{v:.6}");
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

struct ExprParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> ExprParser<'a> {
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

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn starts_with(&self, token: &str) -> bool {
        self.src[self.pos..].starts_with(token)
    }

    fn parse_or(&mut self, depth: usize) -> Result<ProfileCondition, ProfileParseError> {
        if depth > MAX_EXPR_DEPTH {
            return Err(ProfileParseError::DepthLimitExceeded);
        }
        let mut items = vec![self.parse_and(depth + 1)?];
        loop {
            self.skip_ws();
            if self.starts_with("||") {
                self.pos += 2;
                items.push(self.parse_and(depth + 1)?);
            } else {
                break;
            }
        }
        if items.len() == 1 {
            Ok(items.remove(0))
        } else {
            Ok(ProfileCondition::Any(items))
        }
    }

    fn parse_and(&mut self, depth: usize) -> Result<ProfileCondition, ProfileParseError> {
        if depth > MAX_EXPR_DEPTH {
            return Err(ProfileParseError::DepthLimitExceeded);
        }
        let mut items = vec![self.parse_unary(depth + 1)?];
        loop {
            self.skip_ws();
            if self.starts_with("&&") {
                self.pos += 2;
                items.push(self.parse_unary(depth + 1)?);
            } else {
                break;
            }
        }
        if items.len() == 1 {
            Ok(items.remove(0))
        } else {
            Ok(ProfileCondition::All(items))
        }
    }

    fn parse_unary(&mut self, depth: usize) -> Result<ProfileCondition, ProfileParseError> {
        if depth > MAX_EXPR_DEPTH {
            return Err(ProfileParseError::DepthLimitExceeded);
        }
        self.skip_ws();
        if self.starts_with("!") {
            self.pos += 1;
            let inner = self.parse_unary(depth + 1)?;
            return Ok(ProfileCondition::Not(Box::new(inner)));
        }
        if self.starts_with("(") {
            self.pos += 1;
            let inner = self.parse_or(depth + 1)?;
            self.skip_ws();
            if !self.starts_with(")") {
                return Err(ProfileParseError::InvalidCondition(
                    "missing closing ')'".to_owned(),
                ));
            }
            self.pos += 1;
            return Ok(inner);
        }
        self.parse_atom()
    }

    fn parse_ident(&mut self) -> Result<String, ProfileParseError> {
        self.skip_ws();
        let start = self.pos;
        while self.pos < self.bytes.len()
            && (self.bytes[self.pos].is_ascii_alphanumeric() || self.bytes[self.pos] == b'_')
        {
            self.pos += 1;
        }
        if self.pos == start {
            return Err(ProfileParseError::InvalidCondition(format!(
                "expected identifier at byte {}",
                self.pos
            )));
        }
        Ok(self.src[start..self.pos].to_ascii_lowercase())
    }

    fn parse_str_value(&mut self) -> Result<String, ProfileParseError> {
        self.skip_ws();
        if self.starts_with("\"") {
            self.pos += 1;
            let mut out = String::new();
            while self.pos < self.bytes.len() {
                let ch = self.src[self.pos..].chars().next().unwrap();
                self.pos += ch.len_utf8();
                match ch {
                    '"' => return Ok(out),
                    '\\' => {
                        let Some(next) = self.src[self.pos..].chars().next() else {
                            return Err(ProfileParseError::InvalidCondition(
                                "unterminated string escape".to_owned(),
                            ));
                        };
                        self.pos += next.len_utf8();
                        out.push(next);
                    }
                    other => out.push(other),
                }
            }
            return Err(ProfileParseError::InvalidCondition(
                "unterminated string literal".to_owned(),
            ));
        }
        let start = self.pos;
        while self.pos < self.bytes.len()
            && (self.bytes[self.pos].is_ascii_alphanumeric()
                || matches!(self.bytes[self.pos], b'_' | b'-' | b'.'))
        {
            self.pos += 1;
        }
        if self.pos == start {
            return Err(ProfileParseError::InvalidCondition(
                "expected string value".to_owned(),
            ));
        }
        Ok(self.src[start..self.pos].to_owned())
    }

    fn parse_num_token(&mut self) -> Result<&'a str, ProfileParseError> {
        self.skip_ws();
        let start = self.pos;
        while self.pos < self.bytes.len()
            && (self.bytes[self.pos].is_ascii_digit() || self.bytes[self.pos] == b'.')
        {
            self.pos += 1;
        }
        if self.pos == start {
            return Err(ProfileParseError::InvalidCondition(
                "expected numeric literal".to_owned(),
            ));
        }
        Ok(&self.src[start..self.pos])
    }

    fn parse_cmp_op(&mut self) -> Result<CmpOp, ProfileParseError> {
        self.skip_ws();
        for (tok, op) in [
            ("==", CmpOp::Eq),
            ("!=", CmpOp::Ne),
            ("<=", CmpOp::Le),
            (">=", CmpOp::Ge),
            ("<", CmpOp::Lt),
            (">", CmpOp::Gt),
        ] {
            if self.starts_with(tok) {
                self.pos += tok.len();
                return Ok(op);
            }
        }
        Err(ProfileParseError::InvalidCondition(format!(
            "expected comparison operator at byte {}",
            self.pos
        )))
    }

    fn parse_str_op(&mut self) -> Result<StrCmpOp, ProfileParseError> {
        self.skip_ws();
        for (tok, op) in [
            ("==", StrCmpOp::Eq),
            ("!=", StrCmpOp::Ne),
            ("~=", StrCmpOp::Contains),
        ] {
            if self.starts_with(tok) {
                self.pos += tok.len();
                return Ok(op);
            }
        }
        Err(ProfileParseError::InvalidCondition(format!(
            "expected string operator at byte {}",
            self.pos
        )))
    }

    fn parse_bool_field(&mut self, default_if_bare: bool) -> Result<bool, ProfileParseError> {
        self.skip_ws();
        if self.starts_with("==") || self.starts_with("!=") {
            let negate = self.starts_with("!=");
            self.pos += 2;
            let tok = self.parse_ident()?;
            let val = parse_bool(&tok).ok_or_else(|| {
                ProfileParseError::InvalidCondition(format!("expected boolean literal, got {tok}"))
            })?;
            return Ok(if negate { !val } else { val });
        }
        Ok(default_if_bare)
    }

    fn parse_atom(&mut self) -> Result<ProfileCondition, ProfileParseError> {
        let field = self.parse_ident()?;
        match field.as_str() {
            "true" => Ok(ProfileCondition::Always),
            "false" => Ok(ProfileCondition::Not(Box::new(ProfileCondition::Always))),
            "is_hdr" => Ok(ProfileCondition::IsHdr(self.parse_bool_field(true)?)),
            "is_network" => Ok(ProfileCondition::IsNetwork(self.parse_bool_field(true)?)),
            "on_battery" => Ok(ProfileCondition::OnBattery(self.parse_bool_field(true)?)),
            "width" => {
                let op = self.parse_cmp_op()?;
                let num = self.parse_num_token()?.parse::<u32>().map_err(|_| {
                    ProfileParseError::InvalidCondition("invalid u32 for width".to_owned())
                })?;
                Ok(ProfileCondition::Width(op, num))
            }
            "height" => {
                let op = self.parse_cmp_op()?;
                let num = self.parse_num_token()?.parse::<u32>().map_err(|_| {
                    ProfileParseError::InvalidCondition("invalid u32 for height".to_owned())
                })?;
                Ok(ProfileCondition::Height(op, num))
            }
            "bit_depth" => {
                let op = self.parse_cmp_op()?;
                let num = self.parse_num_token()?.parse::<u8>().map_err(|_| {
                    ProfileParseError::InvalidCondition("invalid u8 for bit_depth".to_owned())
                })?;
                Ok(ProfileCondition::BitDepth(op, num))
            }
            "audio_channels" => {
                let op = self.parse_cmp_op()?;
                let num = self.parse_num_token()?.parse::<u8>().map_err(|_| {
                    ProfileParseError::InvalidCondition("invalid u8 for audio_channels".to_owned())
                })?;
                Ok(ProfileCondition::AudioChannels(op, num))
            }
            "fps" => {
                let op = self.parse_cmp_op()?;
                let num = self.parse_num_token()?.parse::<f64>().map_err(|_| {
                    ProfileParseError::InvalidCondition("invalid f64 for fps".to_owned())
                })?;
                if !num.is_finite() {
                    return Err(ProfileParseError::InvalidCondition(
                        "non-finite fps literal".to_owned(),
                    ));
                }
                Ok(ProfileCondition::Fps(op, num))
            }
            "codec" => {
                let op = self.parse_str_op()?;
                let val = self.parse_str_value()?;
                Ok(ProfileCondition::Codec(op, val))
            }
            "file_ext" => {
                let op = self.parse_str_op()?;
                let val = self.parse_str_value()?;
                Ok(ProfileCondition::FileExt(op, val))
            }
            other => Err(ProfileParseError::InvalidCondition(format!(
                "unknown condition field: {other}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_presets_match_expected_media_contexts() {
        let engine = AutoProfileEngine::with_builtins();

        // 4K HDR 5.1 movie
        let hdr_ctx = MediaContext {
            width: 3840,
            height: 2160,
            fps: 23.976,
            is_hdr: true,
            bit_depth: 10,
            codec: "hevc".into(),
            audio_channels: 6,
            file_ext: "mkv".into(),
            is_network: false,
            on_battery: false,
        };
        let eval = engine.evaluate(&hdr_ctx);
        assert_eq!(
            eval.matched_profiles,
            vec!["surround-downmix", "hdr-cinema"]
        );
        assert_eq!(eval.overrides.renderer.as_deref(), Some("wgpu-hdr"));
        assert_eq!(eval.overrides.tone_map.as_deref(), Some("bt2390"));
        assert_eq!(eval.overrides.downmix.as_deref(), Some("stereo-itu-bs775"));
        assert_eq!(eval.overrides.eq_preset.as_deref(), Some("cinema"));

        // SD DVD rip
        let sd_ctx = MediaContext {
            width: 720,
            height: 480,
            fps: 29.97,
            is_hdr: false,
            bit_depth: 8,
            codec: "mpeg2video".into(),
            audio_channels: 2,
            file_ext: "vob".into(),
            is_network: false,
            on_battery: false,
        };
        let sd_eval = engine.evaluate(&sd_ctx);
        assert_eq!(sd_eval.matched_profiles, vec!["sd-upscale-hq"]);
        assert_eq!(sd_eval.overrides.scaler.as_deref(), Some("ewa-lanczos"));
        assert_eq!(sd_eval.overrides.deband, Some(true));

        // 10-bit SDR anime MKV
        let anime_ctx = MediaContext {
            width: 1920,
            height: 1080,
            fps: 23.976,
            is_hdr: false,
            bit_depth: 10,
            codec: "hevc".into(),
            audio_channels: 2,
            file_ext: ".MKV".into(),
            is_network: false,
            on_battery: false,
        };
        let anime_eval = engine.evaluate(&anime_ctx);
        assert_eq!(anime_eval.matched_profiles, vec!["anime-sharp"]);
        assert_eq!(
            anime_eval.overrides.scaler.as_deref(),
            Some("ewa-lanczos-sharp")
        );
        assert_eq!(
            anime_eval.overrides.dither.as_deref(),
            Some("error-diffusion")
        );

        // Battery saver overrides HDR cinema because priority 100 > 60
        let battery_hdr = MediaContext {
            on_battery: true,
            ..hdr_ctx
        };
        let bat_eval = engine.evaluate(&battery_hdr);
        assert_eq!(
            bat_eval.matched_profiles,
            vec!["surround-downmix", "hdr-cinema", "battery-saver"]
        );
        assert_eq!(bat_eval.overrides.renderer.as_deref(), Some("wgpu-fast"));
        assert_eq!(bat_eval.overrides.scaler.as_deref(), Some("bilinear"));
        assert_eq!(bat_eval.overrides.display_sync.as_deref(), Some("audio"));
    }

    #[test]
    fn ini_round_trip_preserves_builtins_and_custom_rules() {
        let mut engine = AutoProfileEngine::with_builtins();
        engine.upsert_profile(AutoProfile::new(
            "network-av1-60",
            75,
            ProfileCondition::All(vec![
                ProfileCondition::IsNetwork(true),
                ProfileCondition::Any(vec![
                    ProfileCondition::Codec(StrCmpOp::Eq, "av1".into()),
                    ProfileCondition::Codec(StrCmpOp::Contains, "vp9".into()),
                ]),
                ProfileCondition::Fps(CmpOp::Ge, 59.94),
                ProfileCondition::Not(Box::new(ProfileCondition::Width(CmpOp::Lt, 1280))),
            ]),
            vec![
                ProfileAction::Renderer("wgpu-fast".into()),
                ProfileAction::DisplaySync("display-drop-frame".into()),
            ],
        ));

        let serialized = engine.to_ini();
        let reparsed = AutoProfileEngine::from_ini(&serialized).expect("INI round-trip");
        assert_eq!(reparsed, engine);

        let stream_ctx = MediaContext {
            width: 1920,
            height: 1080,
            fps: 60.0,
            is_hdr: false,
            bit_depth: 8,
            codec: "AV1".into(),
            audio_channels: 2,
            file_ext: "webm".into(),
            is_network: true,
            on_battery: false,
        };
        let eval = reparsed.evaluate(&stream_ctx);
        assert_eq!(eval.matched_profiles, vec!["network-av1-60"]);
        assert_eq!(
            eval.overrides.display_sync.as_deref(),
            Some("display-drop-frame")
        );
    }

    #[test]
    fn parser_rejects_malformed_and_deep_conditions() {
        assert!(matches!(
            AutoProfileEngine::from_ini("renderer = wgpu"),
            Err(ProfileParseError::KeyOutsideSection { line: 1 })
        ));
        assert!(matches!(
            AutoProfileEngine::from_ini("[profile:bad name]\nrenderer = wgpu"),
            Err(ProfileParseError::InvalidHeader { line: 1 })
        ));
        assert!(matches!(
            AutoProfileEngine::from_ini("[profile:ok]\nunknown_key = 1"),
            Err(ProfileParseError::UnknownKey(_))
        ));
        let deep = format!("{}is_hdr{}", "(".repeat(40), ")".repeat(40));
        assert_eq!(
            ProfileCondition::parse(&deep),
            Err(ProfileParseError::DepthLimitExceeded)
        );
    }
}

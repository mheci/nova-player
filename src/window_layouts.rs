//! UI-free named window layouts.
//!
//! A layout captures the geometry of the main player window and the mini
//! player, plus presentation flags and the monitor each one was captured on.
//! Applying a layout delegates to [`WindowState::restore_main`] and
//! [`WindowState::restore_mini`], so clamping, monitor identity, DPI scaling
//! and off-screen fallback follow exactly the same policy as startup restore.
//! No GPUI, win32 or window-handle types appear here.

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::window_state::{
    DisplayState, MainState, MiniRestore, MiniState, MonitorInfo, Rect, RestorePlan, WindowState,
    SCHEMA_VERSION,
};

/// Version of the JSON exchange/persistence format.
pub const FORMAT_VERSION: u32 = 1;
/// Total layouts (built-ins included) allowed in one library.
pub const MAX_LAYOUTS: usize = 32;
/// Largest accepted layout name, in bytes.
pub const MAX_NAME_BYTES: usize = 64;

struct BuiltinDef {
    name: &'static str,
    /// `None` means "center on the target monitor" (window_state's default plan).
    main: Option<Rect>,
    mini: Option<Rect>,
    display_state: DisplayState,
    always_on_top: bool,
}

/// Read-only presets. Geometry is in physical pixels at 100% DPI; applying
/// rescales it to the caller's current scale.
const BUILTINS: &[BuiltinDef] = &[
    BuiltinDef {
        name: "compact",
        main: Some(Rect {
            x: 80,
            y: 80,
            width: 960,
            height: 600,
        }),
        mini: Some(Rect {
            x: 80,
            y: 80,
            width: 280,
            height: 120,
        }),
        display_state: DisplayState::Normal,
        always_on_top: false,
    },
    BuiltinDef {
        name: "wide",
        main: Some(Rect {
            x: 100,
            y: 60,
            width: 1600,
            height: 900,
        }),
        mini: Some(Rect {
            x: 100,
            y: 60,
            width: 360,
            height: 120,
        }),
        display_state: DisplayState::Normal,
        always_on_top: false,
    },
    BuiltinDef {
        name: "centered",
        main: None,
        mini: None,
        display_state: DisplayState::Normal,
        always_on_top: false,
    },
    BuiltinDef {
        name: "mini",
        main: Some(Rect {
            x: 80,
            y: 80,
            width: 960,
            height: 600,
        }),
        mini: Some(Rect {
            x: 80,
            y: 80,
            width: 300,
            height: 120,
        }),
        display_state: DisplayState::Normal,
        always_on_top: true,
    },
];

/// Case-insensitive check against the built-in preset names.
pub fn is_builtin_name(name: &str) -> bool {
    BUILTINS
        .iter()
        .any(|builtin| builtin.name.eq_ignore_ascii_case(name))
}

/// One named window arrangement. Built-ins are read-only; the flag is never
/// serialized, so an imported file cannot create a read-only layout.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowLayout {
    name: String,
    main: MainState,
    mini: MiniState,
    builtin: bool,
}

impl WindowLayout {
    /// Build a user layout from a snapshot of live window state.
    pub fn from_state(name: impl Into<String>, state: &WindowState) -> Result<Self, String> {
        let name = name.into();
        validate_name(&name)?;
        Ok(Self {
            name,
            main: state.main.clone(),
            mini: state.mini.clone(),
            builtin: false,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn main(&self) -> &MainState {
        &self.main
    }

    pub fn mini(&self) -> &MiniState {
        &self.mini
    }

    pub fn is_builtin(&self) -> bool {
        self.builtin
    }

    pub fn validate(&self) -> Result<(), String> {
        validate_name(&self.name)?;
        self.as_state().validate()
    }

    fn as_state(&self) -> WindowState {
        WindowState {
            schema_version: SCHEMA_VERSION,
            main: self.main.clone(),
            mini: self.mini.clone(),
        }
    }
}

/// Geometry plans for both windows after a layout is applied, in current
/// physical pixels. `mini` is `None` when the layout carries no mini geometry.
#[derive(Debug, Clone, PartialEq)]
pub struct LayoutPlan {
    pub name: String,
    pub main: RestorePlan,
    pub mini: Option<MiniRestore>,
}

/// Layouts plus the built-in presets. Built-ins are always present.
#[derive(Debug, Clone, PartialEq)]
pub struct LayoutLibrary {
    layouts: Vec<WindowLayout>,
}

impl Default for LayoutLibrary {
    fn default() -> Self {
        Self::new()
    }
}

impl LayoutLibrary {
    pub fn new() -> Self {
        let layouts = BUILTINS
            .iter()
            .map(|builtin| WindowLayout {
                name: builtin.name.to_owned(),
                main: MainState {
                    display_state: builtin.display_state,
                    always_on_top: builtin.always_on_top,
                    normal_bounds: builtin.main,
                    ..MainState::default()
                },
                mini: MiniState {
                    bounds: builtin.mini,
                    ..MiniState::default()
                },
                builtin: true,
            })
            .collect();
        Self { layouts }
    }

    pub fn layouts(&self) -> &[WindowLayout] {
        &self.layouts
    }

    pub fn len(&self) -> usize {
        self.layouts.len()
    }

    pub fn is_empty(&self) -> bool {
        self.layouts.is_empty()
    }

    pub fn names(&self) -> Vec<&str> {
        self.layouts.iter().map(|layout| layout.name()).collect()
    }

    pub fn get(&self, name: &str) -> Option<&WindowLayout> {
        self.position(name).map(|index| &self.layouts[index])
    }

    /// Capture live window state into a new user layout. Duplicate names are
    /// rejected; use [`Self::update`] to replace an existing one.
    pub fn save(&mut self, name: &str, state: &WindowState) -> Result<(), String> {
        self.check_new_name(name)?;
        self.check_room()?;
        let layout = WindowLayout::from_state(name, state)?;
        layout.validate()?;
        self.layouts.push(layout);
        Ok(())
    }

    /// Replace the geometry of an existing user layout, keeping its name.
    pub fn update(&mut self, name: &str, state: &WindowState) -> Result<(), String> {
        let index = self
            .position(name)
            .ok_or_else(|| format!("layout not found: {name}"))?;
        if self.layouts[index].builtin {
            return Err(format!(
                "built-in layout is read-only: {}",
                self.layouts[index].name
            ));
        }
        let mut replacement = self.layouts[index].clone();
        replacement.main = state.main.clone();
        replacement.mini = state.mini.clone();
        replacement.validate()?;
        self.layouts[index] = replacement;
        Ok(())
    }

    /// Resolve a layout against the monitors and DPI scale that exist now.
    pub fn apply(
        &self,
        name: &str,
        monitors: &[MonitorInfo],
        current_scale: f32,
    ) -> Result<LayoutPlan, String> {
        let layout = self
            .get(name)
            .ok_or_else(|| format!("layout not found: {name}"))?;
        let state = layout.as_state();
        Ok(LayoutPlan {
            name: layout.name.clone(),
            main: state.restore_main(monitors, current_scale),
            mini: state.restore_mini(monitors, current_scale),
        })
    }

    /// Copy a layout (built-ins can be duplicated into an editable one).
    pub fn duplicate(&mut self, from: &str, to: &str) -> Result<(), String> {
        self.check_new_name(to)?;
        self.check_room()?;
        let index = self
            .position(from)
            .ok_or_else(|| format!("layout not found: {from}"))?;
        let mut copy = self.layouts[index].clone();
        copy.name = to.to_owned();
        copy.builtin = false;
        self.layouts.push(copy);
        Ok(())
    }

    /// Rename a user layout. Built-ins stay immutable.
    pub fn rename(&mut self, from: &str, to: &str) -> Result<(), String> {
        let index = self
            .position(from)
            .ok_or_else(|| format!("layout not found: {from}"))?;
        if self.layouts[index].builtin {
            return Err(format!(
                "built-in layout is read-only: {}",
                self.layouts[index].name
            ));
        }
        if !from.eq_ignore_ascii_case(to) {
            self.check_new_name(to)?;
        }
        self.layouts[index].name = to.to_owned();
        Ok(())
    }

    pub fn delete(&mut self, name: &str) -> Result<(), String> {
        let index = self
            .position(name)
            .ok_or_else(|| format!("layout not found: {name}"))?;
        if self.layouts[index].builtin {
            return Err(format!(
                "built-in layout is read-only: {}",
                self.layouts[index].name
            ));
        }
        self.layouts.remove(index);
        Ok(())
    }

    /// Whole-library invariants: names valid and unique, geometry valid.
    pub fn validate_all(&self) -> Result<(), String> {
        self.check_room()?;
        let mut seen = BTreeSet::new();
        for layout in &self.layouts {
            layout.validate()?;
            if !seen.insert(layout.name.to_ascii_lowercase()) {
                return Err(format!("duplicate layout name: {}", layout.name));
            }
        }
        Ok(())
    }

    /// JSON containing the format version and user layouts' bounds/flags.
    /// Built-ins are recreated on import instead of being stored.
    pub fn export_json(&self) -> Result<String, String> {
        self.validate_all()?;
        let document = LayoutDocument {
            version: FORMAT_VERSION,
            layouts: self
                .layouts
                .iter()
                .filter(|layout| !layout.builtin)
                .map(|layout| ExportedLayout {
                    name: layout.name.clone(),
                    main: layout.main.clone(),
                    mini: layout.mini.clone(),
                })
                .collect(),
        };
        serde_json::to_string_pretty(&document)
            .map_err(|error| format!("serialize layouts: {error}"))
    }

    /// Reject corrupt JSON, wrong versions, unknown fields, built-in or
    /// duplicate names, invalid geometry and over-bound libraries.
    pub fn import_json(text: &str) -> Result<Self, String> {
        let document: LayoutDocument =
            serde_json::from_str(text).map_err(|error| format!("invalid layout JSON: {error}"))?;
        if document.version != FORMAT_VERSION {
            return Err(format!(
                "unsupported layout format version {} (expected {FORMAT_VERSION})",
                document.version
            ));
        }
        let mut library = Self::new();
        let mut seen: BTreeSet<String> = library
            .layouts
            .iter()
            .map(|layout| layout.name.to_ascii_lowercase())
            .collect();
        for exported in document.layouts {
            validate_name(&exported.name)?;
            if is_builtin_name(&exported.name) || !seen.insert(exported.name.to_ascii_lowercase()) {
                return Err(format!("duplicate layout name: {}", exported.name));
            }
            library.check_room()?;
            library.layouts.push(WindowLayout {
                name: exported.name,
                main: exported.main,
                mini: exported.mini,
                builtin: false,
            });
        }
        library.validate_all()?;
        Ok(library)
    }

    pub fn path() -> PathBuf {
        let base = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("nova-player").join("window-layouts.json")
    }

    pub fn load() -> Self {
        Self::load_from(&Self::path())
    }

    /// Corrupt or unknown-version files are ignored (and left untouched).
    pub fn load_from(path: &Path) -> Self {
        match fs::read_to_string(path) {
            Ok(text) => match Self::import_json(&text) {
                Ok(library) => library,
                Err(error) => {
                    crate::diag::error(format_args!(
                        "{error} at {}; using built-in layouts",
                        path.display()
                    ));
                    Self::new()
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::new(),
            Err(error) => {
                crate::diag::error(format_args!(
                    "could not open window layouts at {}: {error}; using built-in layouts",
                    path.display()
                ));
                Self::new()
            }
        }
    }

    pub fn persist(&self) {
        if let Err(error) = self.try_persist() {
            crate::diag::error(format_args!("could not save window layouts: {error}"));
        }
    }

    pub fn try_persist(&self) -> Result<(), String> {
        self.save_to(&Self::path())
    }

    /// Atomic write: temp file, flush, rename, so readers never see a partial file.
    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        let json = self.export_json()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("create directory {}: {error}", parent.display()))?;
        }
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        name.push(format!(
            ".tmp-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let tmp = path.with_file_name(name);
        let result = (|| -> Result<(), String> {
            let mut file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp)
                .map_err(|error| format!("open temp file {}: {error}", tmp.display()))?;
            file.write_all(json.as_bytes())
                .map_err(|error| format!("write temp file: {error}"))?;
            file.sync_all()
                .map_err(|error| format!("flush temp file: {error}"))?;
            drop(file);
            fs::rename(&tmp, path).map_err(|error| format!("replace {}: {error}", path.display()))
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }

    fn position(&self, name: &str) -> Option<usize> {
        self.layouts
            .iter()
            .position(|layout| layout.name.eq_ignore_ascii_case(name))
    }

    fn check_new_name(&self, name: &str) -> Result<(), String> {
        validate_name(name)?;
        if self.position(name).is_some() {
            return Err(format!("layout already exists: {name}"));
        }
        Ok(())
    }

    fn check_room(&self) -> Result<(), String> {
        if self.layouts.len() >= MAX_LAYOUTS {
            return Err(format!("too many layouts (max {MAX_LAYOUTS})"));
        }
        Ok(())
    }
}

fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("layout name is empty".into());
    }
    if name.len() > MAX_NAME_BYTES {
        return Err(format!("layout name exceeds {MAX_NAME_BYTES} bytes"));
    }
    if name.trim() != name || name.chars().any(char::is_control) {
        return Err(format!("invalid layout name: {name:?}"));
    }
    Ok(())
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExportedLayout {
    name: String,
    main: MainState,
    mini: MiniState,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LayoutDocument {
    version: u32,
    layouts: Vec<ExportedLayout>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn monitor(name: &str, x: i32, y: i32, w: i32, h: i32) -> MonitorInfo {
        MonitorInfo::new(name, Rect::new(x, y, w, h), Rect::new(x, y, w, h - 48))
    }

    fn dual() -> Vec<MonitorInfo> {
        vec![
            monitor("DISPLAY1", 0, 0, 1920, 1080),
            monitor("DISPLAY2", 1920, 0, 1920, 1080),
        ]
    }

    fn sample() -> WindowState {
        let mut state = WindowState::default();
        state.main.display_state = DisplayState::Normal;
        state.main.always_on_top = true;
        state.main.dpi_scale = 1.0;
        state.main.monitor = Some(dual()[0].clone());
        state.main.set_normal_bounds(Rect::new(100, 120, 1280, 760));
        state.mini.dpi_scale = 1.0;
        state.mini.monitor = Some(dual()[1].clone());
        state.mini.set_bounds(Rect::new(2200, 150, 320, 140));
        state
    }

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nova-window-layouts-test-{}-{label}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn builtins_are_valid_read_only_and_duplicable() {
        let mut library = LayoutLibrary::new();
        assert_eq!(library.len(), BUILTINS.len());
        assert_eq!(library.names(), vec!["compact", "wide", "centered", "mini"]);
        library.validate_all().unwrap();
        assert!(is_builtin_name("COMPACT"));
        assert!(!is_builtin_name("missing"));

        for name in ["compact", "wide", "centered", "mini"] {
            let layout = library.get(name).unwrap();
            assert!(layout.is_builtin());
            assert!(layout.validate().is_ok());
            assert!(library.update(name, &sample()).is_err());
            assert!(library.rename(name, "renamed").is_err());
            assert!(library.delete(name).is_err());
            let plan = library.apply(name, &dual(), 1.0).unwrap();
            assert_eq!(plan.name, name);
            assert!(plan.main.bounds.width > 0);
        }

        library.duplicate("compact", "My compact").unwrap();
        let copy = library.get("My compact").unwrap();
        assert!(!copy.is_builtin());
        assert_eq!(copy.main(), library.get("compact").unwrap().main());
        library.update("My compact", &sample()).unwrap();
        assert!(library.get("My compact").unwrap().main().always_on_top);
    }

    #[test]
    fn apply_clamps_to_the_nearest_work_area_and_centers_off_screen_bounds() {
        let mut library = LayoutLibrary::new();
        let mut state = WindowState::default();
        state
            .main
            .set_normal_bounds(Rect::new(1700, 900, 1280, 760));
        library.save("straddling", &state).unwrap();
        let plan = library.apply("straddling", &dual(), 1.0).unwrap();
        assert_eq!(plan.main.monitor.as_ref().unwrap().name, "DISPLAY2");
        assert_eq!(plan.main.bounds, Rect::new(1920, 272, 1280, 760));
        assert!(plan.main.adjusted);

        state
            .main
            .set_normal_bounds(Rect::new(-9_000, -9_000, 1280, 760));
        library.update("straddling", &state).unwrap();
        let off_screen = library.apply("straddling", &dual(), 1.0).unwrap();
        assert_eq!(off_screen.main.bounds, Rect::new(320, 136, 1280, 760));
        assert_eq!(off_screen.main.monitor.as_ref().unwrap().name, "DISPLAY1");
        assert!(off_screen.main.adjusted);
        assert!(library.apply("missing", &dual(), 1.0).is_err());
    }

    #[test]
    fn removed_monitor_clamps_and_saved_layout_is_unchanged() {
        let mut library = LayoutLibrary::new();
        let mut state = WindowState::default();
        state.main.monitor = Some(dual()[1].clone());
        state
            .main
            .set_normal_bounds(Rect::new(2200, 150, 1280, 760));
        library.save("second", &state).unwrap();

        let plan = library.apply("second", &[dual()[0].clone()], 1.0).unwrap();
        assert_eq!(plan.main.monitor.as_ref().unwrap().name, "DISPLAY1");
        assert_eq!(plan.main.bounds, Rect::new(640, 150, 1280, 760));
        assert!(plan.main.adjusted);
        assert_eq!(
            library
                .get("second")
                .unwrap()
                .main()
                .monitor
                .as_ref()
                .unwrap()
                .name,
            "DISPLAY2"
        );
    }

    #[test]
    fn dpi_change_rescales_main_and_mini_with_integral_pixels() {
        let mut library = LayoutLibrary::new();
        let mut state = WindowState::default();
        state.main.monitor = Some(dual()[0].clone());
        state.main.set_normal_bounds(Rect::new(100, 100, 1280, 760));
        state.mini.monitor = Some(dual()[0].clone());
        state.mini.set_bounds(Rect::new(100, 100, 320, 140));
        library.save("scaled", &state).unwrap();

        let plan = library.apply("scaled", &dual(), 1.5).unwrap();
        assert_eq!(plan.main.dpi_scale, 1.5);
        assert_eq!(plan.main.bounds, Rect::new(0, 0, 1920, 1032));
        assert_eq!(plan.mini.unwrap().bounds, Rect::new(150, 150, 480, 210));
    }

    #[test]
    fn crud_keeps_names_unique_and_preserves_flags() {
        let mut library = LayoutLibrary::new();
        library.save("My layout", &sample()).unwrap();
        assert!(library.save("my layout", &sample()).is_err());
        assert!(library.save("compact", &sample()).is_err());
        assert!(library.duplicate("My layout", "MY LAYOUT").is_err());
        assert!(library.rename("My layout", "wide").is_err());
        assert!(library.update("missing", &sample()).is_err());

        library.rename("My layout", "Desk").unwrap();
        assert!(library.get("My layout").is_none());
        let saved = library.get("Desk").unwrap();
        assert!(saved.main().always_on_top);
        assert_eq!(saved.main().display_state, DisplayState::Normal);
        assert_eq!(saved.mini().bounds, Some(Rect::new(2200, 150, 320, 140)));

        library.duplicate("Desk", "Copy").unwrap();
        assert_eq!(
            library.get("Copy").unwrap().main(),
            library.get("Desk").unwrap().main()
        );
        library.delete("Copy").unwrap();
        assert!(library.delete("missing").is_err());
        library.validate_all().unwrap();
    }

    #[test]
    fn bounds_reject_invalid_names_and_too_many_layouts() {
        let mut library = LayoutLibrary::new();
        let long = "x".repeat(MAX_NAME_BYTES + 1);
        for name in ["", " padded ", "a\nb", long.as_str()] {
            assert!(library.save(name, &sample()).is_err(), "{name:?}");
        }
        for index in 0..MAX_LAYOUTS - BUILTINS.len() {
            library.save(&format!("user-{index}"), &sample()).unwrap();
        }
        assert!(library.save("one-too-many", &sample()).is_err());
        assert!(library.duplicate("compact", "one-too-many").is_err());
    }

    #[test]
    fn export_import_round_trips_user_layouts_and_bounds() {
        let mut library = LayoutLibrary::new();
        library.duplicate("wide", "Cinema").unwrap();
        library.update("Cinema", &sample()).unwrap();
        let json = library.export_json().unwrap();
        assert!(json.contains("\"version\""));
        assert!(json.contains("\"main\""));
        assert!(json.contains("\"mini\""));
        assert!(!json.contains("\"builtin\""));

        let imported = LayoutLibrary::import_json(&json).unwrap();
        assert_eq!(imported, library);
        assert_eq!(
            imported.get("Cinema").unwrap().main(),
            library.get("Cinema").unwrap().main()
        );
        assert_eq!(imported.len(), BUILTINS.len() + 1);
    }

    #[test]
    fn import_rejects_corrupt_unknown_and_duplicate_input() {
        let bad = vec![
            "{ not json",
            "",
            "{}",
            r#"{"version":2,"layouts":[]}"#,
            r#"{"version":1,"layouts":[],"extra":1}"#,
            r#"{"version":1,"layouts":[{"name":"x","main":{},"mini":{},"extra":1}]}"#,
            r#"{"version":1,"layouts":[{"name":"compact","main":{},"mini":{}}]}"#,
            r#"{"version":1,"layouts":[{"name":"x","main":{},"mini":{}},{"name":"X","main":{},"mini":{}}]}"#,
            r#"{"version":1,"layouts":[{"name":" padded ","main":{},"mini":{}}]}"#,
            r#"{"version":1,"layouts":[{"name":"x","main":{"normal_bounds":{"x":0,"y":0,"width":0,"height":100}},"mini":{}}]}"#,
            r#"{"version":1,"layouts":[{"name":"x","main":{"display_state":"weird"},"mini":{}}]}"#,
        ];
        for text in bad {
            assert!(LayoutLibrary::import_json(text).is_err(), "{text}");
        }
        // An absurd rect is rejected by window_state's shared validation.
        let too_big = serde_json::to_string(&LayoutDocument {
            version: FORMAT_VERSION,
            layouts: vec![ExportedLayout {
                name: "x".to_owned(),
                main: MainState {
                    normal_bounds: Some(Rect::new(0, 0, 99_999, 100)),
                    ..MainState::default()
                },
                mini: MiniState::default(),
            }],
        })
        .unwrap();
        assert!(LayoutLibrary::import_json(&too_big).is_err());
        assert!(LayoutLibrary::import_json(&LayoutLibrary::new().export_json().unwrap()).is_ok());
    }

    #[test]
    fn persistence_round_trips_and_corrupt_file_falls_back_without_destruction() {
        let dir = temp_dir("persistence");
        let path = dir.join("window-layouts.json");
        let mut library = LayoutLibrary::new();
        library.duplicate("centered", "Desk").unwrap();
        library.update("Desk", &sample()).unwrap();
        library.save_to(&path).unwrap();
        assert_eq!(LayoutLibrary::load_from(&path), library);

        let bad = r#"{"version":99,"layouts":[]}"#;
        fs::write(&path, bad).unwrap();
        assert_eq!(LayoutLibrary::load_from(&path), LayoutLibrary::new());
        assert_eq!(fs::read_to_string(&path).unwrap(), bad);
        let missing = dir.join("missing.json");
        assert_eq!(LayoutLibrary::load_from(&missing), LayoutLibrary::new());
        fs::remove_dir_all(dir).unwrap();
    }
}

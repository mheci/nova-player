//! UI-free portable-mode path resolution.
//!
//! A `nova-portable.ini` or `portable` marker beside the executable roots all
//! mutable state in `<exe dir>/data`; `--portable-data <dir>` and
//! `NOVA_PORTABLE_DATA` do the same without a marker. This module only resolves
//! paths: it never creates, writes or deletes files.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Either file next to the executable enables portable mode.
pub const MARKER_FILES: [&str; 2] = ["nova-portable.ini", "portable"];
/// Default portable root, relative to the executable folder.
pub const DATA_DIR: &str = "data";
pub const DATA_FLAG: &str = "--portable-data";
pub const DATA_ENV: &str = "NOVA_PORTABLE_DATA";

/// Where the data root came from. `Fallback` means portable mode was requested
/// but the chosen root was unusable, so `%APPDATA%` paths are returned instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Default,
    Marker,
    Flag,
    Env,
    Fallback,
}

impl Mode {
    pub fn is_portable(self) -> bool {
        matches!(self, Self::Marker | Self::Flag | Self::Env)
    }
}

/// All mutable state paths for one launch. Never writes or creates anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataPaths {
    pub root: PathBuf,
    pub settings: PathBuf,
    pub database: PathBuf,
    pub cache: PathBuf,
    pub log: PathBuf,
    pub mode: Mode,
    /// Reason portable mode was refused; callers should pass this to `diag::warn`.
    pub warning: Option<String>,
}

impl DataPaths {
    fn new(root: PathBuf, mode: Mode, warning: Option<String>) -> Self {
        Self {
            settings: root.join("settings.json"),
            database: root.join("library.sqlite3"),
            cache: root.join("cache"),
            log: root.join("nova.log"),
            root,
            mode,
            warning,
        }
    }

    /// Resolve a caller-supplied path under `root`, refusing escapes.
    pub fn join(&self, relative: &Path) -> Option<PathBuf> {
        join_under(&self.root, relative)
    }
}

/// True when a portable marker sits beside `exe_dir`.
pub fn marker_present(exe_dir: &Path) -> bool {
    MARKER_FILES.iter().any(|name| exe_dir.join(name).exists())
}

/// Resolve from the real executable, command line and environment.
pub fn from_env() -> DataPaths {
    let appdata = std::env::var_os("APPDATA");
    let flag = parse_flag(std::env::args_os());
    let env = std::env::var_os(DATA_ENV);
    match std::env::current_exe() {
        Ok(exe) => match exe.parent() {
            Some(dir) => {
                resolve_with_appdata(dir, flag.as_deref(), env.as_deref(), appdata.as_deref())
            }
            None => DataPaths::new(appdata_root(appdata.as_deref()), Mode::Default, None),
        },
        Err(_) => DataPaths::new(appdata_root(appdata.as_deref()), Mode::Default, None),
    }
}

/// Marker > flag > env > default. An unusable portable root falls back to
/// `%APPDATA%` with a warning rather than writing outside the portable root.
pub fn resolve(exe_dir: &Path, flag: Option<&Path>, env: Option<&OsStr>) -> DataPaths {
    let appdata = std::env::var_os("APPDATA");
    resolve_with_appdata(exe_dir, flag, env, appdata.as_deref())
}

fn resolve_with_appdata(
    exe_dir: &Path,
    flag: Option<&Path>,
    env: Option<&OsStr>,
    appdata: Option<&OsStr>,
) -> DataPaths {
    let default_root = appdata_root(appdata);
    let mut warning = None;

    if marker_present(exe_dir) {
        let root = exe_dir.join(DATA_DIR);
        if writable_dir(&root) {
            return DataPaths::new(root, Mode::Marker, None);
        }
        push_warning(
            &mut warning,
            format!(
                "portable data folder {} is not writable; using {}",
                root.display(),
                default_root.display()
            ),
        );
        return DataPaths::new(default_root, Mode::Fallback, warning);
    }

    if let Some(raw) = flag {
        match validate_override(raw, exe_dir) {
            Ok(root) => return DataPaths::new(root, Mode::Flag, warning),
            Err(reason) => push_warning(&mut warning, reason),
        }
    }
    if let Some(raw) = env {
        match validate_override(Path::new(raw), exe_dir) {
            Ok(root) => return DataPaths::new(root, Mode::Env, warning),
            Err(reason) => push_warning(&mut warning, reason),
        }
    }
    DataPaths::new(default_root, Mode::Default, warning)
}

/// Accept `--portable-data <dir>` and `--portable-data=<dir>`.
fn parse_flag(args: impl IntoIterator<Item = OsString>) -> Option<PathBuf> {
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if arg.as_os_str() == OsStr::new(DATA_FLAG) {
            return args.next().map(PathBuf::from);
        }
        let text = arg.to_string_lossy();
        if let Some(value) = text.strip_prefix(&format!("{DATA_FLAG}=")) {
            return Some(PathBuf::from(value));
        }
    }
    None
}

fn appdata_root(appdata: Option<&OsStr>) -> PathBuf {
    appdata
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("nova-player")
}

/// Relative overrides anchor at the executable folder; absolute ones are
/// accepted as given. `..`, empty paths and drive-relative paths are refused.
fn validate_override(raw: &Path, exe_dir: &Path) -> Result<PathBuf, String> {
    if raw.as_os_str().is_empty() || raw.to_string_lossy().contains('\0') {
        return Err("empty or invalid --portable-data path; ignored".to_owned());
    }
    if raw.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!(
            "--portable-data path may not contain '..': {}; ignored",
            raw.display()
        ));
    }
    let absolute = raw.is_absolute();
    if !absolute && raw.components().any(|c| matches!(c, Component::Prefix(_))) {
        return Err(format!(
            "drive-relative --portable-data path is not allowed: {}; ignored",
            raw.display()
        ));
    }
    let root = if absolute {
        raw.to_path_buf()
    } else {
        exe_dir.join(raw)
    };
    if !writable_dir(&root) {
        return Err(format!(
            "portable data directory {} is not writable; ignored",
            root.display()
        ));
    }
    Ok(root)
}

/// Join a relative path under `root`, rejecting absolute paths and traversal.
/// When both paths exist, canonicalization also rejects symlink/junction escapes.
pub fn join_under(root: &Path, relative: &Path) -> Option<PathBuf> {
    let mut out = root.to_path_buf();
    for component in relative.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(segment) => {
                if segment.to_string_lossy().contains('\0') {
                    return None;
                }
                out.push(segment);
            }
            Component::ParentDir | Component::Prefix(_) | Component::RootDir => return None,
        }
    }
    if out.exists() && root.exists() {
        let real_root = root.canonicalize().ok()?;
        if !out.canonicalize().ok()?.starts_with(&real_root) {
            return None;
        }
    }
    Some(out)
}

/// Metadata-only writability check so this module never writes a probe file.
fn writable_dir(path: &Path) -> bool {
    let Some(existing) = path.ancestors().find(|p| p.exists()) else {
        return false;
    };
    let Ok(meta) = fs::metadata(existing) else {
        return false;
    };
    if !meta.is_dir() || !writable_metadata(&meta) {
        return false;
    }
    if path.exists() {
        return fs::metadata(path)
            .map(|m| m.is_dir() && writable_metadata(&m))
            .unwrap_or(false);
    }
    true
}

#[cfg(windows)]
fn writable_metadata(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    // shortcut: FILE_ATTRIBUTE_READONLY only; ACL-denied writes surface to callers.
    meta.file_attributes() & 1 == 0
}

#[cfg(not(windows))]
fn writable_metadata(meta: &fs::Metadata) -> bool {
    !meta.permissions().readonly()
}

fn push_warning(slot: &mut Option<String>, message: String) {
    match slot {
        Some(current) => {
            current.push_str("; ");
            current.push_str(&message);
        }
        None => *slot = Some(message),
    }
}

#[cfg(test)]
// The lint targets Unix mode bits; this crate only builds on Windows.
#[allow(clippy::permissions_set_readonly_false)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "nova-portable-test-{}-{label}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn make_writable(&self) {
            let mut permissions = fs::metadata(&self.0).unwrap().permissions();
            permissions.set_readonly(false);
            fs::set_permissions(&self.0, permissions).unwrap();
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            self.make_writable();
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn appdata() -> OsString {
        OsString::from(r"C:\Users\test\AppData\Roaming")
    }

    #[test]
    fn marker_files_are_detected_beside_the_executable() {
        let dir = TempDir::new("marker");
        assert!(!marker_present(dir.path()));
        fs::write(dir.path().join("nova-portable.ini"), "").unwrap();
        assert!(marker_present(dir.path()));
        fs::remove_file(dir.path().join("nova-portable.ini")).unwrap();
        assert!(!marker_present(dir.path()));
        fs::write(dir.path().join("portable"), "").unwrap();
        assert!(marker_present(dir.path()));
    }

    #[test]
    fn marker_beats_flag_and_env() {
        let exe = TempDir::new("precedence");
        let flag_dir = TempDir::new("flag");
        let env_dir = TempDir::new("env");
        fs::write(exe.path().join("portable"), "").unwrap();
        let paths = resolve_with_appdata(
            exe.path(),
            Some(flag_dir.path()),
            Some(env_dir.path().as_os_str()),
            Some(&appdata()),
        );
        assert_eq!(paths.mode, Mode::Marker);
        assert_eq!(paths.root, exe.path().join(DATA_DIR));
        assert!(paths.warning.is_none());
    }

    #[test]
    fn flag_beats_env_and_default() {
        let exe = TempDir::new("flag-wins");
        let flag_dir = TempDir::new("flag-root");
        let env_dir = TempDir::new("env-root");
        let paths = resolve_with_appdata(
            exe.path(),
            Some(flag_dir.path()),
            Some(env_dir.path().as_os_str()),
            Some(&appdata()),
        );
        assert_eq!(paths.mode, Mode::Flag);
        assert_eq!(paths.root, flag_dir.path());
    }

    #[test]
    fn env_is_used_when_there_is_no_flag() {
        let exe = TempDir::new("env");
        let env_dir = TempDir::new("env-root");
        let paths = resolve_with_appdata(
            exe.path(),
            None,
            Some(env_dir.path().as_os_str()),
            Some(&appdata()),
        );
        assert_eq!(paths.mode, Mode::Env);
        assert_eq!(paths.root, env_dir.path());
    }

    #[test]
    fn missing_marker_and_overrides_use_default_paths() {
        let exe = TempDir::new("default");
        let paths = resolve_with_appdata(exe.path(), None, None, Some(&appdata()));
        assert_eq!(paths.mode, Mode::Default);
        assert!(!paths.mode.is_portable());
        assert_eq!(
            paths.root,
            appdata().into_string().unwrap() + r"\nova-player"
        );
        assert_eq!(paths.settings, paths.root.join("settings.json"));
        assert_eq!(paths.database, paths.root.join("library.sqlite3"));
        assert_eq!(paths.log, paths.root.join("nova.log"));
        assert_eq!(paths.cache, paths.root.join("cache"));
    }

    #[test]
    fn unwritable_portable_root_falls_back_with_warning() {
        let exe = TempDir::new("unwritable");
        let data = exe.path().join(DATA_DIR);
        fs::create_dir(&data).unwrap();
        let mut permissions = fs::metadata(&data).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&data, permissions).unwrap();
        fs::write(exe.path().join("portable"), "").unwrap();

        let paths = resolve_with_appdata(exe.path(), None, None, Some(&appdata()));
        assert_eq!(paths.mode, Mode::Fallback);
        assert_eq!(
            paths.root,
            appdata().into_string().unwrap() + r"\nova-player"
        );
        let warning = paths.warning.unwrap();
        assert!(warning.contains("writable"), "{warning}");
        assert!(
            warning.contains(&appdata().into_string().unwrap()),
            "{warning}"
        );

        let mut permissions = fs::metadata(&data).unwrap().permissions();
        permissions.set_readonly(false);
        fs::set_permissions(&data, permissions).unwrap();
    }

    #[test]
    fn traversal_in_override_is_rejected() {
        let exe = TempDir::new("traversal");
        let paths = resolve_with_appdata(
            exe.path(),
            Some(Path::new(r"..\outside")),
            None,
            Some(&appdata()),
        );
        assert_eq!(paths.mode, Mode::Default);
        assert!(paths.warning.unwrap().contains(".."));

        assert!(join_under(exe.path(), Path::new(r"cache\..\..\outside")).is_none());
        assert!(join_under(exe.path(), Path::new(r"C:\outside")).is_none());
        assert_eq!(
            join_under(exe.path(), Path::new(r"cache\artwork")),
            Some(exe.path().join("cache").join("artwork"))
        );
    }

    #[test]
    fn invalid_flag_falls_through_to_env() {
        let exe = TempDir::new("invalid-flag");
        let file = exe.path().join("not-a-directory");
        fs::write(&file, "").unwrap();
        let env_dir = TempDir::new("env-root");
        let paths = resolve_with_appdata(
            exe.path(),
            Some(&file),
            Some(env_dir.path().as_os_str()),
            Some(&appdata()),
        );
        assert_eq!(paths.mode, Mode::Env);
        assert_eq!(paths.root, env_dir.path());
        assert!(paths.warning.unwrap().contains("writable"));
    }

    #[test]
    fn empty_flag_is_ignored() {
        let exe = TempDir::new("empty-flag");
        let paths = resolve_with_appdata(exe.path(), Some(Path::new("")), None, Some(&appdata()));
        assert_eq!(paths.mode, Mode::Default);
        assert!(paths.warning.is_some());
    }

    #[test]
    fn flag_parser_accepts_both_forms() {
        let args = [
            OsString::from("nova-player.exe"),
            OsString::from(DATA_FLAG),
            OsString::from(r"D:\nova-data"),
        ];
        assert_eq!(parse_flag(args), Some(PathBuf::from(r"D:\nova-data")));
        let args = [OsString::from(format!("{DATA_FLAG}=D:\\nova-data"))];
        assert_eq!(parse_flag(args), Some(PathBuf::from(r"D:\nova-data")));
        assert_eq!(parse_flag([OsString::from("--other")]), None);
    }

    #[test]
    fn every_resolved_path_stays_under_the_portable_root() {
        let exe = TempDir::new("containment");
        let flag_dir = TempDir::new("flag-root");
        let paths = resolve_with_appdata(exe.path(), Some(flag_dir.path()), None, Some(&appdata()));
        assert!(paths.mode.is_portable());
        for path in [&paths.settings, &paths.database, &paths.cache, &paths.log] {
            assert!(path.starts_with(&paths.root), "{}", path.display());
        }
    }
}

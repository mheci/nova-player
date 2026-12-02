use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Once;

use crate::tool_install::ToolInstallError;

static TOOLS_PATH_INIT: Once = Once::new();

pub fn bundled_tool(exe: &Path, file_name: &str) -> Option<PathBuf> {
    let path = exe.parent()?.join("tools").join(file_name);
    path.is_file().then_some(path)
}

pub fn prepend_bundled_tools_to_path() {
    TOOLS_PATH_INIT.call_once(|| {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(tools) = exe.parent() {
                prepend_tools_to_path(&tools.join("tools"));
            }
        }
        prepend_tools_to_path(&user_tools_dir());
    });
}

pub fn prepend_tools_to_path(tools: &Path) {
    if !tools.is_dir() {
        return;
    }
    let current = std::env::var_os("PATH").unwrap_or_default();
    if std::env::split_paths(&current).any(|path| path == tools) {
        return;
    }
    let paths = std::iter::once(tools.to_path_buf()).chain(std::env::split_paths(&current));
    if let Ok(path) = std::env::join_paths(paths) {
        std::env::set_var("PATH", path);
    }
}

/// Where Nova installs tool updates when the exe has no bundled `tools` folder.
pub fn user_tools_dir() -> PathBuf {
    #[cfg(windows)]
    {
        let local = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        local.join("nova-player").join("tools")
    }
    #[cfg(not(windows))]
    {
        crate::app_dirs::data_dir()
            .join("nova-player")
            .join("tools")
    }
}

/// Pick the folder a verified tool update replaces. A bundled `tools` folder
/// wins (that is where the Setup put the tools) but must be writable.
pub fn install_dir(exe: &Path) -> Result<PathBuf, ToolInstallError> {
    if let Some(dir) = exe.parent().map(|dir| dir.join("tools")) {
        if dir.is_dir() {
            let probe = dir.join(".nova-write-probe");
            match fs::write(&probe, b"") {
                Ok(()) => {
                    let _ = fs::remove_file(&probe);
                    return Ok(dir);
                }
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                    return Err(ToolInstallError::ReadOnly)
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(user_tools_dir())
}

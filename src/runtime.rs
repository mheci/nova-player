use std::path::{Path, PathBuf};
use std::sync::Once;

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

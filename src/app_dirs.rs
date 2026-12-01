//! Per-user directories for mutable player state.
//!
//! Windows keeps the existing `%APPDATA%` / `%LOCALAPPDATA%` layout. Wayland
//! desktops use the XDG base-directory variables with the usual home fallbacks.

use std::path::PathBuf;

pub fn config_dir() -> PathBuf {
    #[cfg(windows)]
    {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
    }
    #[cfg(not(windows))]
    {
        xdg("XDG_CONFIG_HOME", ".config")
    }
}

pub fn data_dir() -> PathBuf {
    #[cfg(windows)]
    {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
    }
    #[cfg(not(windows))]
    {
        xdg("XDG_DATA_HOME", ".local/share")
    }
}

pub fn cache_dir() -> PathBuf {
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
    }
    #[cfg(not(windows))]
    {
        xdg("XDG_CACHE_HOME", ".cache")
    }
}

/// `nova-player` under the platform config root, matching Windows' existing
/// `%APPDATA%\nova-player` location.
pub fn app_config_dir() -> PathBuf {
    config_dir().join("nova-player")
}

#[cfg(not(windows))]
fn xdg(variable: &str, fallback: &str) -> PathBuf {
    if let Some(value) = std::env::var_os(variable) {
        if !value.is_empty() {
            return PathBuf::from(value);
        }
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(fallback)
}

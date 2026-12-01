//! Wayland single-instance handoff over a per-user Unix socket.
//!
//! The listener is created before the first window, so a second launch can
//! forward its open request instead of starting another player. The socket is
//! removed when the guard drops.

use std::io::Write;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

/// Result of the startup single-instance check.
#[derive(Debug)]
pub enum Instance {
    First(SingleInstanceGuard),
    AlreadyRunning,
    AlreadyStarting,
}

#[derive(Debug)]
pub struct SingleInstanceGuard {
    path: PathBuf,
    listener: UnixListener,
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = self.listener.set_nonblocking(true);
    }
}

impl SingleInstanceGuard {
    /// Blocking accept with a short timeout, used by the host's poll loop.
    pub fn accept(&self) -> Option<UnixStream> {
        self.listener.set_nonblocking(true).ok()?;
        match self.listener.accept() {
            Ok((stream, _)) => Some(stream),
            Err(_) => None,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Acquire the per-user socket. If another player owns it, forward one
/// activation byte and return [`Instance::AlreadyRunning`].
pub fn acquire(scope: &str) -> std::io::Result<Instance> {
    let path = socket_path(scope);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match UnixListener::bind(&path) {
        Ok(listener) => Ok(Instance::First(SingleInstanceGuard { path, listener })),
        Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
            match UnixStream::connect(&path) {
                Ok(mut stream) => {
                    let _ = stream.write_all(b"activate");
                    Ok(Instance::AlreadyRunning)
                }
                Err(_) => {
                    // Stale socket from a crashed player.
                    let _ = std::fs::remove_file(&path);
                    match UnixListener::bind(&path) {
                        Ok(listener) => Ok(Instance::First(SingleInstanceGuard { path, listener })),
                        Err(_) => Ok(Instance::AlreadyStarting),
                    }
                }
            }
        }
        Err(error) => Err(error),
    }
}

pub fn mark_main_window(_: ()) {}

pub fn find_existing_window() -> Option<()> {
    None
}

fn socket_path(scope: &str) -> PathBuf {
    let suffix: String = scope
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.') {
                ch
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    runtime.join(format!("nova-player-{suffix}.sock"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_path_sanitizes_scope() {
        let path = socket_path(r"..\Global\Nova:Player*?");
        let name = path.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("nova-player-"));
        assert!(name
            .trim_start_matches("nova-player-")
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.')));
    }
}

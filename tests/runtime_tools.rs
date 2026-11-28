use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        loop {
            let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("nova-player-{label}-{}-{id}", std::process::id()));
            match std::fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("could not create {}: {error}", path.display()),
            }
        }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct EnvGuard(Vec<(&'static str, Option<OsString>)>);

impl EnvGuard {
    fn new(keys: &[&'static str]) -> Self {
        Self(
            keys.iter()
                .map(|key| (*key, std::env::var_os(key)))
                .collect(),
        )
    }

    fn set(&self, key: &'static str, value: &std::path::Path) {
        std::env::set_var(key, value);
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, value) in &self.0 {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

#[test]
fn bundled_tools_are_discovered_with_dummy_files_and_path() {
    let temp = TempDir::new("runtime-tools");
    let tools = temp.0.join("tools");
    let external = temp.0.join("external");
    std::fs::create_dir(&tools).unwrap();
    std::fs::create_dir(&external).unwrap();
    for name in ["ffmpeg.exe", "ffprobe.exe", "mpv.exe", "yt-dlp.exe"] {
        std::fs::write(tools.join(name), b"dummy").unwrap();
    }
    std::fs::write(external.join("mpv.exe"), b"dummy").unwrap();
    std::fs::write(external.join("yt-dlp.exe"), b"dummy").unwrap();

    let keys = [
        "PATH",
        "NOVA_MPV",
        "NOVA_YTDLP",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
        "LOCALAPPDATA",
        "APPDATA",
    ];
    let guard = EnvGuard::new(&keys);
    guard.set("PATH", &external);
    guard.set("NOVA_MPV", &temp.0.join("missing-mpv.exe"));
    guard.set("NOVA_YTDLP", &temp.0.join("missing-yt-dlp.exe"));
    for key in [
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
        "LOCALAPPDATA",
        "APPDATA",
    ] {
        guard.set(key, &temp.0);
    }

    nova_player::runtime::prepend_tools_to_path(&tools);
    nova_player::runtime::prepend_tools_to_path(&tools);
    let paths: Vec<_> = std::env::split_paths(&std::env::var_os("PATH").unwrap()).collect();
    assert_eq!(paths.first(), Some(&tools));
    assert_eq!(paths.iter().filter(|path| **path == tools).count(), 1);
    assert!(paths.contains(&external));

    let exe = temp.0.join("nova-player.exe");
    assert_eq!(
        nova_player::runtime::bundled_tool(&exe, "mpv.exe"),
        Some(tools.join("mpv.exe"))
    );
    assert_eq!(nova_player::mpv::find_mpv(), Some(tools.join("mpv.exe")));
    assert_eq!(
        nova_player::ytdlp::find_ytdlp(),
        Some(tools.join("yt-dlp.exe"))
    );

    let ffmpeg = ffmpeg_sidecar::paths::ffmpeg_path();
    assert_eq!(ffmpeg.to_string_lossy(), "ffmpeg");
    let resolved_ffmpeg = paths
        .iter()
        .map(|directory| directory.join("ffmpeg.exe"))
        .find(|path| path.is_file());
    assert_eq!(resolved_ffmpeg, Some(tools.join("ffmpeg.exe")));

    std::fs::remove_file(tools.join("mpv.exe")).unwrap();
    std::fs::remove_file(tools.join("yt-dlp.exe")).unwrap();
    assert_eq!(nova_player::mpv::find_mpv(), Some(external.join("mpv.exe")));
    assert_eq!(
        nova_player::ytdlp::find_ytdlp(),
        Some(external.join("yt-dlp.exe"))
    );
}

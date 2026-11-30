//! Small, dependency-free diagnostics: one timestamped line per event in
//! `%APPDATA%\nova-player\nova.log`, with stderr fallback and simple rotation.
//! Nothing here may panic; every I/O error is ignored.

use std::fmt::Display;
use std::fs::{metadata, remove_file, rename, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, Once};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_LOG_BYTES: u64 = 1024 * 1024;

static LOG_PATH: Mutex<Option<PathBuf>> = Mutex::new(None);
static WRITE_LOCK: Mutex<()> = Mutex::new(());

/// Install the panic hook and prepare the log file. Safe to call repeatedly.
pub fn init() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let dir = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .map(|p| p.join("nova-player"));
        install(dir);
    });
}

/// Path currently used for `nova.log`, if diagnostics were initialized.
pub fn log_path() -> Option<PathBuf> {
    lock(&LOG_PATH).clone()
}

pub fn error(msg: impl Display) {
    write_log("ERROR", msg);
}

pub fn warn(msg: impl Display) {
    write_log("WARN", msg);
}

pub fn info(msg: impl Display) {
    write_log("INFO", msg);
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn install(dir: Option<PathBuf>) {
    let path = dir.map(|d| d.join("nova.log"));
    let usable = match &path {
        Some(p) => {
            if let Some(parent) = p.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            OpenOptions::new().create(true).append(true).open(p).is_ok()
        }
        None => false,
    };
    if usable {
        *lock(&LOG_PATH) = path;
    }

    std::panic::set_hook(Box::new(|info| {
        let payload = info.payload();
        let msg = payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("unknown panic");
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()));
        write_log(
            "PANIC",
            format_args!("{} at {}", msg, location.as_deref().unwrap_or("unknown")),
        );
    }));
}

fn write_log(level: &str, msg: impl Display) {
    let text = msg.to_string();
    let path = lock(&LOG_PATH).clone();
    match path {
        Some(path) => append_line(&path, level, &text, MAX_LOG_BYTES),
        None => {
            let _guard = lock(&WRITE_LOCK);
            let _ = writeln!(
                std::io::stderr().lock(),
                "{} {} {}",
                timestamp(),
                level,
                sanitize(&text)
            );
        }
    }
}

/// Append one sanitized line, rotating `nova.log` to `nova.log.1` when full.
fn append_line(path: &Path, level: &str, msg: &str, max_bytes: u64) {
    let _guard = lock(&WRITE_LOCK);
    let entry = format!("{} {} {}\n", timestamp(), level, sanitize(msg));
    let full = metadata(path)
        .map(|m| m.len().saturating_add(entry.len() as u64) > max_bytes)
        .unwrap_or(false);
    if full {
        let rotated = path.with_extension("log.1");
        let _ = remove_file(&rotated);
        // shortcut: if rotation fails, keep appending rather than discard logs.
        let _ = rename(path, &rotated);
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(entry.as_bytes());
    }
}

/// Control characters (including newlines) must never split a log entry.
fn sanitize(msg: &str) -> String {
    msg.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}",
        sod / 3600,
        (sod % 3600) / 60,
        sod % 60
    )
}

/// Days since 1970-01-01 -> UTC calendar date (Hinnant's civil_from_days).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nova-diag-test-{}-{label}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn rotation_keeps_new_log_under_cap_and_preserves_old_one() {
        let dir = temp_dir("rotate");
        let path = dir.join("nova.log");
        append_line(&path, "WARN", &"a".repeat(200), 256);
        append_line(&path, "ERROR", &"b".repeat(200), 256);
        let old = std::fs::read_to_string(path.with_extension("log.1")).unwrap();
        let current = std::fs::read_to_string(&path).unwrap();
        assert!(old.contains("WARN aaaa"));
        assert!(current.contains("ERROR bbbb"));
        assert!(current.len() as u64 <= 256);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn panic_formatting_stays_on_one_line() {
        let dir = temp_dir("panic");
        let path = dir.join("nova.log");
        append_line(&path, "PANIC", "boom\nsecond\tline\rmore", 1024);
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 1);
        assert!(text.contains("boom second line more"));
        assert!(text.contains("PANIC"));
        assert!(text.chars().next().is_some_and(|c| c.is_ascii_digit()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_writes_do_not_interleave_lines() {
        let dir = temp_dir("threads");
        let path = dir.join("nova.log");
        let threads: Vec<_> = (0..4)
            .map(|t| {
                let path = path.clone();
                thread::spawn(move || {
                    for i in 0..25 {
                        append_line(&path, "INFO", &format!("thread-{t}-event-{i}"), 100_000);
                    }
                })
            })
            .collect();
        for t in threads {
            let _ = t.join();
        }
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 100);
        for t in 0..4 {
            for i in 0..25 {
                assert!(text.contains(&format!("thread-{t}-event-{i}")));
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn utc_timestamp_format_is_stable() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_343), (2025, 9, 12));
        assert_eq!(timestamp().len(), 19);
    }
}

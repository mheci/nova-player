//! Deterministic stand-in for the yt-dlp executable used by integration tests.
//!
//! The test URL selects the fixture: `https://fixture.test/<case>?run=<pid>`.
//! Supports `--config-locations <file>` just like real yt-dlp, recording both
//! raw OS `argv` (`<case>.argv`) and expanded effective arguments (`<case>.args`)
//! so tests can verify secret-free OS process listings and full option delivery.

use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread;
use std::time::Duration;

fn main() -> ExitCode {
    let raw_argv: Vec<String> = env::args().skip(1).collect();
    let args = match expand_args(&raw_argv) {
        Ok(expanded) => expanded,
        Err(error) => {
            eprintln!("mock yt-dlp: invalid config-locations: {error}");
            return ExitCode::from(2);
        }
    };

    if args.iter().any(|argument| argument == "--version") {
        // Reject any positional/URL arguments passed alongside `--version`.
        let allowed = args
            .iter()
            .all(|arg| matches!(arg.as_str(), "--ignore-config" | "--version"));
        if !allowed {
            eprintln!("mock yt-dlp: unexpected extra arguments with --version");
            return ExitCode::from(2);
        }
        let _ = write_version_args(&raw_argv);
        println!("2026.01.01");
        return ExitCode::SUCCESS;
    }

    let Some(url) = args.last() else {
        eprintln!("mock yt-dlp: missing URL");
        return ExitCode::from(2);
    };
    let Some((case, run)) = parse_url(url) else {
        eprintln!("mock yt-dlp: unsupported test URL");
        return ExitCode::from(2);
    };
    if let Err(error) = write_records(&case, &run, &raw_argv, &args) {
        eprintln!("mock yt-dlp: could not record argv: {error}");
        return ExitCode::from(2);
    }

    match case.as_str() {
        "error" => {
            eprintln!(
                "ERROR: unable to download https://user:pass@fixture.test/private?token=SECRET#frag"
            );
            ExitCode::from(1)
        }
        "exit7" => {
            eprintln!("mock yt-dlp: plain failure");
            ExitCode::from(7)
        }
        "badjson" => {
            println!("{{not json");
            ExitCode::SUCCESS
        }
        c if c.starts_with("sleep") => {
            thread::sleep(Duration::from_secs(30));
            ExitCode::SUCCESS
        }
        _ => print_fixture(&case),
    }
}

fn expand_args(raw: &[String]) -> std::io::Result<Vec<String>> {
    let mut out = Vec::new();
    let mut idx = 0;
    while idx < raw.len() {
        if raw[idx] == "--config-locations" {
            let Some(cfg_path) = raw.get(idx + 1) else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "missing --config-locations path",
                ));
            };
            let content = fs::read_to_string(Path::new(cfg_path))?;
            for line in content.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                out.extend(unquote_line(trimmed));
            }
            idx += 2;
        } else {
            out.push(raw[idx].clone());
            idx += 1;
        }
    }
    Ok(out)
}

fn unquote_line(line: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut chars = line.chars().peekable();
    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }
        if ch == '"' {
            chars.next();
            let mut token = String::new();
            while let Some(c) = chars.next() {
                if c == '\\' {
                    if let Some(escaped) = chars.next() {
                        token.push(escaped);
                    }
                } else if c == '"' {
                    break;
                } else {
                    token.push(c);
                }
            }
            tokens.push(token);
        } else {
            let mut token = String::new();
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() {
                    break;
                }
                token.push(c);
                chars.next();
            }
            tokens.push(token);
        }
    }
    tokens
}

fn parse_url(url: &str) -> Option<(String, String)> {
    let (_, rest) = url.split_once("://")?;
    let (authority, rest) = rest.split_once('/')?;
    if authority != "fixture.test" {
        return None;
    }
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let case = path.trim_matches('/');
    if case.is_empty()
        || !case
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return None;
    }
    let run = query
        .split('&')
        .find_map(|pair| pair.strip_prefix("run="))
        .filter(|run| !run.is_empty() && run.bytes().all(|byte| byte.is_ascii_digit()))?;
    Some((case.to_owned(), run.to_owned()))
}

fn write_version_args(raw_argv: &[String]) -> std::io::Result<()> {
    let directory = env::temp_dir().join("nova-ytdlp-mock");
    fs::create_dir_all(&directory)?;
    fs::write(directory.join("last_version.argv"), raw_argv.join("\n"))
}

fn write_records(
    case: &str,
    run: &str,
    raw_argv: &[String],
    effective_args: &[String],
) -> std::io::Result<()> {
    let directory = env::temp_dir().join("nova-ytdlp-mock").join(run);
    fs::create_dir_all(&directory)?;
    fs::write(directory.join(format!("{case}.argv")), raw_argv.join("\n"))?;
    fs::write(
        directory.join(format!("{case}.args")),
        effective_args.join("\n"),
    )?;
    fs::write(
        directory.join(format!("{case}.pid")),
        std::process::id().to_string(),
    )
}

fn print_fixture(case: &str) -> ExitCode {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(format!("{case}.json"));
    match fs::read(&path) {
        Ok(bytes) => match std::io::stdout().write_all(&bytes) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("mock yt-dlp: could not write JSON: {error}");
                ExitCode::from(2)
            }
        },
        Err(_) => {
            eprintln!("mock yt-dlp: fixture not found");
            ExitCode::from(2)
        }
    }
}

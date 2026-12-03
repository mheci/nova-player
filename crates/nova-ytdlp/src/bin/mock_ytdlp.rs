//! Deterministic stand-in for the yt-dlp executable used by integration tests.
//!
//! The test URL selects the fixture: `https://fixture.test/<case>?run=<pid>`.
//! The mock writes its argv to the temp directory so tests can assert on
//! cookies, headers, proxy and safety flags. It never touches the network.

use std::env;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::thread;
use std::time::Duration;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|argument| argument == "--version") {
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
    if let Err(error) = write_args(&case, &run, &args) {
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
        "sleep" => {
            thread::sleep(Duration::from_secs(30));
            ExitCode::SUCCESS
        }
        _ => print_fixture(&case),
    }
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

fn write_args(case: &str, run: &str, args: &[String]) -> std::io::Result<()> {
    let directory = env::temp_dir().join("nova-ytdlp-mock").join(run);
    fs::create_dir_all(&directory)?;
    let path = directory.join(format!("{case}.args"));
    fs::write(path, args.join("\n"))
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

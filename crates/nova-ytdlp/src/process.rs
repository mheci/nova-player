//! Process execution and cancellation.

use std::ffi::OsString;
use std::fmt;
use std::io::{self, Read};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::config::{find_ytdlp, is_executable, CookieSource, YtdlpOptions};
use crate::error::YtdlpError;
use crate::json::{parse_metadata, VideoInfo};
use crate::redact::redact_text;
use crate::select::{select_stream, FormatSelection, ResolvedStream};
use crate::urls::normalize_input_url;

/// Maximum accepted metadata JSON.
pub const METADATA_OUTPUT_LIMIT: usize = 8 * 1024 * 1024;
const VERSION_OUTPUT_LIMIT: usize = 4 * 1024;
const STDERR_OUTPUT_LIMIT: usize = 64 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Cooperative cancellation token for a blocking probe.
#[derive(Clone, Debug, Default)]
pub struct CancelToken {
    cancelled: Arc<AtomicBool>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// A configured yt-dlp executable.
#[derive(Clone)]
pub struct Ytdlp {
    program: PathBuf,
    options: YtdlpOptions,
}

impl fmt::Debug for Ytdlp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ytdlp")
            .field("program", &"<yt-dlp>")
            .field("options", &self.options)
            .finish()
    }
}

impl Ytdlp {
    /// Use an explicit executable. `.bat`/`.cmd` wrappers are rejected.
    pub fn new(program: impl Into<PathBuf>, options: YtdlpOptions) -> Result<Self, YtdlpError> {
        options.validate()?;
        let program = program.into();
        if !program.is_file() {
            return Err(YtdlpError::ProgramNotFound);
        }
        if !is_executable(&program) {
            return Err(YtdlpError::InvalidProgram(
                "choose the yt-dlp executable, not a .bat/.cmd script",
            ));
        }
        Ok(Self { program, options })
    }

    /// Find yt-dlp and configure it.
    pub fn discover(options: YtdlpOptions) -> Result<Self, YtdlpError> {
        options.validate()?;
        let program = find_ytdlp().ok_or(YtdlpError::ProgramNotFound)?;
        Self::new(program, options)
    }

    /// The options used by this client.
    pub fn options(&self) -> &YtdlpOptions {
        &self.options
    }

    /// Run `yt-dlp --version` without a URL.
    pub fn version(&self, cancel: &CancelToken) -> Result<String, YtdlpError> {
        let output = self.run(RunKind::Version, None, cancel)?;
        let text = String::from_utf8(output.data).map_err(|_| YtdlpError::InvalidUtf8)?;
        let text = text.trim();
        if text.is_empty() || text.len() > 128 || text.chars().any(char::is_control) {
            return Err(YtdlpError::InvalidMetadata("version"));
        }
        Ok(text.to_owned())
    }

    /// Resolve a page URL to validated metadata and direct formats.
    ///
    /// Blocking: call from a worker thread.
    pub fn probe(&self, url: &str, cancel: &CancelToken) -> Result<VideoInfo, YtdlpError> {
        let url = normalize_input_url(url)?;
        let output = self.run(RunKind::Metadata, Some(&url), cancel)?;
        let text = String::from_utf8(output.data).map_err(|_| YtdlpError::InvalidUtf8)?;
        parse_metadata(&text)
    }

    /// Probe and select in one call. Blocking: call from a worker thread.
    ///
    /// Callers that need a quality list should call [`Self::probe`] once and
    /// then [`select_stream`] to avoid a second yt-dlp invocation.
    pub fn resolve(
        &self,
        url: &str,
        selection: FormatSelection,
        cancel: &CancelToken,
    ) -> Result<ResolvedStream, YtdlpError> {
        let info = self.probe(url, cancel)?;
        select_stream(&info, selection)
    }

    fn run(
        &self,
        kind: RunKind,
        url: Option<&str>,
        cancel: &CancelToken,
    ) -> Result<Output, YtdlpError> {
        if cancel.is_cancelled() {
            return Err(YtdlpError::Cancelled);
        }
        let args = build_args(&self.options, kind, url);
        let mut command = Command::new(&self.program);
        command
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = command.spawn().map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => YtdlpError::ProgramNotFound,
            kind => YtdlpError::Io(kind),
        })?;
        if cancel.is_cancelled() {
            terminate(&mut child);
            return Err(YtdlpError::Cancelled);
        }
        let Some(stdout) = child.stdout.take() else {
            terminate(&mut child);
            return Err(YtdlpError::Io(io::ErrorKind::Other));
        };
        let Some(stderr) = child.stderr.take() else {
            terminate(&mut child);
            return Err(YtdlpError::Io(io::ErrorKind::Other));
        };

        let stdout_limit = kind.stdout_limit();
        let (stdout_tx, stdout_rx) = mpsc::channel();
        let stdout_worker = thread::Builder::new()
            .name("nova-ytdlp-stdout".into())
            .spawn(move || {
                let _ = stdout_tx.send(read_capture(stdout, stdout_limit, false));
            });
        if let Err(error) = stdout_worker {
            terminate(&mut child);
            return Err(YtdlpError::Io(error.kind()));
        }
        let (stderr_tx, stderr_rx) = mpsc::channel();
        let stderr_worker = thread::Builder::new()
            .name("nova-ytdlp-stderr".into())
            .spawn(move || {
                let _ = stderr_tx.send(read_capture(stderr, STDERR_OUTPUT_LIMIT, true));
            });
        if let Err(error) = stderr_worker {
            terminate(&mut child);
            let _ = stdout_rx.recv_timeout(Duration::from_secs(1));
            return Err(YtdlpError::Io(error.kind()));
        }

        let deadline = Instant::now() + self.options.timeout;
        let status = loop {
            if cancel.is_cancelled() {
                terminate(&mut child);
                drain(&stdout_rx, &stderr_rx);
                return Err(YtdlpError::Cancelled);
            }
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        terminate(&mut child);
                        drain(&stdout_rx, &stderr_rx);
                        return Err(YtdlpError::Timeout);
                    }
                    thread::sleep(POLL_INTERVAL);
                }
                Err(error) => {
                    terminate(&mut child);
                    drain(&stdout_rx, &stderr_rx);
                    return Err(YtdlpError::Io(error.kind()));
                }
            }
        };

        if cancel.is_cancelled() {
            drain(&stdout_rx, &stderr_rx);
            return Err(YtdlpError::Cancelled);
        }
        let stdout = stdout_rx
            .recv_timeout(Duration::from_secs(1))
            .map_err(|_| YtdlpError::Io(io::ErrorKind::TimedOut))?;
        let stderr = stderr_rx
            .recv_timeout(Duration::from_secs(1))
            .map_err(|_| YtdlpError::Io(io::ErrorKind::TimedOut))?;
        for capture in [&stdout, &stderr] {
            if let Some(kind) = capture.read_error {
                return Err(YtdlpError::Io(kind));
            }
        }
        if !status.success() {
            return Err(YtdlpError::Exit {
                code: status.code(),
                detail: failure_detail(&stderr, &stdout),
            });
        }
        if stdout.truncated {
            return Err(YtdlpError::OutputTooLarge);
        }
        Ok(Output { data: stdout.data })
    }
}

#[derive(Clone, Copy)]
enum RunKind {
    Metadata,
    Version,
}

impl RunKind {
    fn stdout_limit(self) -> usize {
        match self {
            Self::Metadata => METADATA_OUTPUT_LIMIT,
            Self::Version => VERSION_OUTPUT_LIMIT,
        }
    }
}

struct Output {
    data: Vec<u8>,
}

#[derive(Default)]
struct Capture {
    data: Vec<u8>,
    truncated: bool,
    read_error: Option<io::ErrorKind>,
}

impl Capture {
    fn append(&mut self, chunk: &[u8], limit: usize, keep_tail: bool) {
        if !keep_tail {
            let take = chunk.len().min(limit.saturating_sub(self.data.len()));
            self.data.extend_from_slice(&chunk[..take]);
            self.truncated |= take < chunk.len();
            return;
        }
        if chunk.len() >= limit {
            self.data.clear();
            self.data.extend_from_slice(&chunk[chunk.len() - limit..]);
            self.truncated = true;
            return;
        }
        let excess = self
            .data
            .len()
            .saturating_add(chunk.len())
            .saturating_sub(limit);
        if excess > 0 {
            self.data.drain(..excess);
            self.truncated = true;
        }
        self.data.extend_from_slice(chunk);
    }
}

fn read_capture(mut reader: impl Read + Send, limit: usize, keep_tail: bool) -> Capture {
    let mut capture = Capture::default();
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => capture.append(&chunk[..count], limit, keep_tail),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => {
                capture.read_error = Some(error.kind());
                break;
            }
        }
    }
    capture
}

fn build_args(options: &YtdlpOptions, kind: RunKind, url: Option<&str>) -> Vec<OsString> {
    let mut args: Vec<OsString> = [
        "--ignore-config",
        "--no-warnings",
        "--no-playlist",
        "--no-progress",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    match &options.cookies {
        CookieSource::None => {}
        CookieSource::File(path) => {
            args.push("--cookies".into());
            args.push(path.as_os_str().to_owned());
        }
        CookieSource::Browser(browser) => {
            args.push(format!("--cookies-from-browser={browser}").into());
        }
    }
    if let Some(proxy) = &options.proxy {
        args.push(format!("--proxy={}", proxy.as_str()).into());
    }
    for (name, value) in options.request_headers.iter() {
        args.push(format!("--add-header={name}: {value}").into());
    }
    for argument in &options.extractor_args {
        args.push(format!("--extractor-args={argument}").into());
    }
    if let Some(timeout) = options.socket_timeout {
        args.push(format!("--socket-timeout={}", timeout.as_secs().max(1)).into());
    }
    match kind {
        RunKind::Metadata => args.push("-J".into()),
        RunKind::Version => args.push("--version".into()),
    }
    if let Some(url) = url {
        args.push("--".into());
        args.push(url.into());
    }
    args
}

fn redact_header_line(line: &str) -> Option<String> {
    const SENSITIVE: [&str; 6] = [
        "cookie",
        "authorization",
        "proxy-authorization",
        "set-cookie",
        "x-api-key",
        "x-goog-po-token",
    ];
    let lower = line.to_ascii_lowercase();
    for name in SENSITIVE {
        let Some(index) = lower.find(name) else {
            continue;
        };
        let rest = &line[index + name.len()..];
        if rest.starts_with(':') || rest.starts_with('=') {
            return Some(format!("{} <redacted>", &line[..index + name.len()]));
        }
    }
    None
}

fn failure_detail(stderr: &Capture, stdout: &Capture) -> String {
    let source = if stderr.data.is_empty() {
        stdout
    } else {
        stderr
    };
    let text = String::from_utf8_lossy(&source.data);
    let mut lines: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            let clean: String = line
                .chars()
                .map(|ch| if ch.is_control() { ' ' } else { ch })
                .collect();
            let clean = redact_header_line(&clean).unwrap_or(clean);
            redact_text(&clean).chars().take(512).collect()
        })
        .collect();
    lines.reverse();
    lines.truncate(6);
    lines.reverse();
    let mut detail = lines.join(" | ");
    if source.truncated {
        detail.push_str(" [output truncated]");
    }
    if detail.is_empty() {
        "no diagnostic output".into()
    } else {
        detail.chars().take(2048).collect()
    }
}

fn drain(stdout: &mpsc::Receiver<Capture>, stderr: &mpsc::Receiver<Capture>) {
    let _ = stdout.recv_timeout(Duration::from_secs(1));
    let _ = stderr.recv_timeout(Duration::from_secs(1));
}

fn terminate(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::{build_args, failure_detail, Capture, RunKind};
    use crate::config::{CookieSource, YtdlpOptions};
    use crate::headers::Headers;
    use crate::urls::ProxyUrl;
    use std::time::Duration;

    #[test]
    fn metadata_args_keep_the_url_last_and_add_safety_flags() {
        let options = YtdlpOptions {
            cookies: CookieSource::Browser("firefox".into()),
            proxy: Some(ProxyUrl::parse("http://user:pass@127.0.0.1:8080").unwrap()),
            request_headers: Headers::from_pairs([("Authorization", "Bearer SECRET")]).unwrap(),
            extractor_args: vec!["youtube:player_client=tv".into()],
            socket_timeout: Some(Duration::from_secs(30)),
            ..YtdlpOptions::default()
        };
        let args: Vec<String> = build_args(
            &options,
            RunKind::Metadata,
            Some("https://example.test/watch?v=abc"),
        )
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
        assert_eq!(args[0], "--ignore-config");
        assert!(args.contains(&"--no-warnings".to_owned()));
        assert!(args.contains(&"--no-playlist".to_owned()));
        assert!(args.contains(&"--no-progress".to_owned()));
        assert!(args.contains(&"--cookies-from-browser=firefox".to_owned()));
        assert!(args.contains(&"--proxy=http://user:pass@127.0.0.1:8080".to_owned()));
        assert!(args.contains(&"--add-header=Authorization: Bearer SECRET".to_owned()));
        assert!(args.contains(&"--extractor-args=youtube:player_client=tv".to_owned()));
        assert!(args.contains(&"--socket-timeout=30".to_owned()));
        assert!(args.contains(&"-J".to_owned()));
        assert_eq!(
            &args[args.len() - 2..],
            ["--", "https://example.test/watch?v=abc"]
        );
    }

    #[test]
    fn version_args_have_no_url_or_separator() {
        let args: Vec<String> = build_args(&YtdlpOptions::default(), RunKind::Version, None)
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(&"--version".to_owned()));
        assert!(!args.contains(&"--".to_owned()));
    }

    #[test]
    fn failure_detail_redacts_urls_and_sensitive_header_lines() {
        let stderr = Capture {
            data: b"ERROR https://user:pass@example.test/private?token=SECRET#frag\n\
                    Cookie: session=SECRET2\n\
                    --add-header=Authorization: Bearer SECRET3"
                .to_vec(),
            ..Capture::default()
        };
        let detail = failure_detail(&stderr, &Capture::default());
        assert!(!detail.contains("SECRET"));
        assert!(!detail.contains("pass"));
        assert!(!detail.contains("/private"));
        assert!(detail.contains("example.test"));
        assert!(detail.contains("Cookie <redacted>"));
        assert!(detail.contains("Authorization <redacted>"));
    }

    #[test]
    fn capture_keeps_tail_for_stderr_but_head_for_stdout() {
        let mut tail = Capture::default();
        tail.append(b"0123456789", 5, true);
        assert_eq!(tail.data, b"56789");
        assert!(tail.truncated);
        let mut head = Capture::default();
        head.append(b"0123456789", 5, false);
        assert_eq!(head.data, b"01234");
        assert!(head.truncated);
    }
}

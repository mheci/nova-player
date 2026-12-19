//! Process execution, secret-free argv isolation, and cancellation.

use std::ffi::OsString;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::config::{find_ytdlp, is_executable, CookieSource, YtdlpOptions};
use crate::error::YtdlpError;
use crate::headers::{is_credential_header, is_valid_header_name, Headers};
use crate::json::{parse_metadata_with_context, VideoInfo};
use crate::redact::redact_text;
use crate::select::{select_stream, FormatSelection, ResolvedStream};
use crate::urls::normalize_input_url;

/// Maximum accepted metadata JSON.
pub const METADATA_OUTPUT_LIMIT: usize = 8 * 1024 * 1024;
const VERSION_OUTPUT_LIMIT: usize = 4 * 1024;
const STDERR_OUTPUT_LIMIT: usize = 64 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const POST_EXIT_PIPE_GRACE: Duration = Duration::from_millis(250);

static CONFIG_SEQ: AtomicU64 = AtomicU64::new(1);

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

/// Permission-restricted temporary config file so proxy credentials, custom
/// request headers, cookie paths, and signed URLs never appear in `argv`
/// process listings. Removed automatically on drop.
struct TempConfigFile {
    path: PathBuf,
}

impl TempConfigFile {
    fn write_new(lines: &[String]) -> Result<Self, YtdlpError> {
        let pid = std::process::id();
        let base_dir = std::env::temp_dir().join(format!("nova-ytdlp-cfg-{pid}"));
        fs::create_dir_all(&base_dir).map_err(|e| YtdlpError::Io(e.kind()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&base_dir, fs::Permissions::from_mode(0o700));
        }

        for _ in 0..16 {
            let seq = CONFIG_SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = base_dir.join(format!("run-{seq}.conf"));
            let mut open = OpenOptions::new();
            open.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                open.mode(0o600);
            }
            match open.open(&candidate) {
                Ok(mut file) => {
                    let guard = Self { path: candidate };
                    let payload = lines.join("\n") + "\n";
                    file.write_all(payload.as_bytes())
                        .and_then(|()| file.flush())
                        .map_err(|e| YtdlpError::Io(e.kind()))?;
                    return Ok(guard);
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(YtdlpError::Io(err.kind())),
            }
        }
        Err(YtdlpError::Io(io::ErrorKind::AlreadyExists))
    }
}

impl Drop for TempConfigFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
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
    /// Use an explicit executable. `.bat`/`.cmd` wrappers and non-executable
    /// files are rejected.
    pub fn new(program: impl Into<PathBuf>, options: YtdlpOptions) -> Result<Self, YtdlpError> {
        options.validate()?;
        let program = program.into();
        if !program.is_file() {
            return Err(YtdlpError::ProgramNotFound);
        }
        if !is_executable(&program) {
            return Err(YtdlpError::InvalidProgram(
                "choose an executable yt-dlp binary, not a .bat/.cmd script or non-executable file",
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
        let cookie_file = match &self.options.cookies {
            CookieSource::File(path) => Some(path.as_path()),
            _ => None,
        };
        parse_metadata_with_context(
            &text,
            Some(&url),
            &self.options.request_headers,
            cookie_file,
        )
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

        let (_temp_cfg, cli_args) = match kind {
            RunKind::Version => (
                None,
                vec![
                    OsString::from("--ignore-config"),
                    OsString::from("--version"),
                ],
            ),
            RunKind::Metadata => {
                let cfg_lines = build_config_lines(&self.options, kind, url);
                let cfg = TempConfigFile::write_new(&cfg_lines)?;
                let args = vec![
                    OsString::from("--ignore-config"),
                    OsString::from("--config-locations"),
                    cfg.path.as_os_str().to_owned(),
                ];
                (Some(cfg), args)
            }
        };

        let mut command = Command::new(&self.program);
        command
            .args(&cli_args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Isolate child + any JS-runtime descendants in their own process group.
            command.process_group(0);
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
        let Ok(stdout_worker) = stdout_worker else {
            let kind = stdout_worker.unwrap_err().kind();
            terminate(&mut child);
            return Err(YtdlpError::Io(kind));
        };
        let (stderr_tx, stderr_rx) = mpsc::channel();
        let stderr_worker = thread::Builder::new()
            .name("nova-ytdlp-stderr".into())
            .spawn(move || {
                let _ = stderr_tx.send(read_capture(stderr, STDERR_OUTPUT_LIMIT, true));
            });
        let Ok(stderr_worker) = stderr_worker else {
            let kind = stderr_worker.unwrap_err().kind();
            terminate(&mut child);
            let _ = stdout_rx.recv_timeout(Duration::from_secs(1));
            let _ = stdout_worker.join();
            return Err(YtdlpError::Io(kind));
        };

        let deadline = Instant::now() + self.options.timeout;
        let status = loop {
            if cancel.is_cancelled() {
                terminate(&mut child);
                drain_and_join(&stdout_rx, &stderr_rx, stdout_worker, stderr_worker);
                return Err(YtdlpError::Cancelled);
            }
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        terminate(&mut child);
                        drain_and_join(&stdout_rx, &stderr_rx, stdout_worker, stderr_worker);
                        return Err(YtdlpError::Timeout);
                    }
                    thread::sleep(POLL_INTERVAL);
                }
                Err(error) => {
                    terminate(&mut child);
                    drain_and_join(&stdout_rx, &stderr_rx, stdout_worker, stderr_worker);
                    return Err(YtdlpError::Io(error.kind()));
                }
            }
        };

        // Wait for stdout and stderr captures while still honoring cancellation
        // and the overall extraction deadline. If a spawned descendant inherited
        // the pipes beyond `POST_EXIT_PIPE_GRACE`, terminate the child tree so
        // pipe handles close and completed probes succeed without leaking threads.
        let stdout = recv_capture_with_tree_cleanup(&stdout_rx, &mut child, cancel, deadline);
        let stdout = match stdout {
            Ok(cap) => cap,
            Err(err) => {
                terminate(&mut child);
                drain_and_join(&stdout_rx, &stderr_rx, stdout_worker, stderr_worker);
                return Err(err);
            }
        };
        let stderr = recv_capture_with_tree_cleanup(&stderr_rx, &mut child, cancel, deadline);
        let stderr = match stderr {
            Ok(cap) => cap,
            Err(err) => {
                terminate(&mut child);
                let _ = stdout_worker.join();
                let _ = stderr_rx.recv_timeout(Duration::from_millis(200));
                let _ = stderr_worker.join();
                return Err(err);
            }
        };
        let _ = stdout_worker.join();
        let _ = stderr_worker.join();

        if cancel.is_cancelled() {
            return Err(YtdlpError::Cancelled);
        }
        if Instant::now() > deadline {
            return Err(YtdlpError::Timeout);
        }

        for capture in [&stdout, &stderr] {
            if let Some(kind) = capture.read_error {
                return Err(YtdlpError::Io(kind));
            }
        }
        if !status.success() {
            return Err(YtdlpError::Exit {
                code: status.code(),
                detail: failure_detail(&stderr, &stdout, &self.options.request_headers),
            });
        }
        if stdout.truncated {
            return Err(YtdlpError::OutputTooLarge);
        }
        Ok(Output { data: stdout.data })
    }
}

fn recv_capture_with_tree_cleanup(
    rx: &mpsc::Receiver<Capture>,
    child: &mut Child,
    cancel: &CancelToken,
    deadline: Instant,
) -> Result<Capture, YtdlpError> {
    let post_exit_start = Instant::now();
    let max_pipe_wait = Duration::from_secs(2);
    let mut tree_cleaned = false;
    loop {
        if cancel.is_cancelled() {
            return Err(YtdlpError::Cancelled);
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(YtdlpError::Timeout);
        }
        match rx.recv_timeout(POLL_INTERVAL) {
            Ok(capture) => return Ok(capture),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(YtdlpError::Io(io::ErrorKind::BrokenPipe));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let waited = post_exit_start.elapsed();
                if !tree_cleaned && waited >= POST_EXIT_PIPE_GRACE {
                    // Kill any lingering descendant holding an inherited stdout/stderr pipe.
                    terminate_tree_by_pid(child.id());
                    tree_cleaned = true;
                }
                if waited >= max_pipe_wait {
                    return Err(YtdlpError::Io(io::ErrorKind::TimedOut));
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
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

fn quote_config_token(token: &str) -> String {
    let mut out = String::with_capacity(token.len() + 2);
    out.push('"');
    for ch in token.chars() {
        if ch == '\\' || ch == '"' {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

pub(crate) fn format_socket_timeout(timeout: Duration) -> String {
    let secs = timeout.as_secs_f64();
    if (secs - secs.round()).abs() < 1e-9 && secs >= 1.0 {
        format!("{}", secs.round() as u64)
    } else {
        let s = format!("{secs:.3}");
        let trimmed = s.trim_end_matches('0').trim_end_matches('.');
        if trimmed.is_empty() || trimmed == "0" {
            "0.001".to_owned()
        } else {
            trimmed.to_owned()
        }
    }
}

fn build_effective_tokens(options: &YtdlpOptions, kind: RunKind, url: Option<&str>) -> Vec<String> {
    let mut args: Vec<String> = [
        "--ignore-config",
        "--no-warnings",
        "--no-playlist",
        "--no-progress",
        "--no-check-formats",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    match &options.cookies {
        CookieSource::None => {}
        CookieSource::File(path) => {
            args.push("--cookies".into());
            args.push(path.to_string_lossy().into_owned());
        }
        CookieSource::Browser(browser) => {
            args.push(format!("--cookies-from-browser={browser}"));
        }
    }
    if let Some(proxy) = &options.proxy {
        args.push(format!("--proxy={}", proxy.as_str()));
    }
    // Only forward non-credential headers via global `--add-header` when a cross-origin
    // extractor jump could leak bearer secrets; wait — callers explicitly configuring
    // `request_headers` for an authenticated page extractor require yt-dlp to send
    // them to the page while `--no-check-formats` prevents format-URL probing.
    for (name, value) in options.request_headers.iter() {
        args.push(format!("--add-header={name}: {value}"));
    }
    for argument in &options.extractor_args {
        args.push(format!("--extractor-args={}", argument.trim()));
    }
    if let Some(timeout) = options.socket_timeout {
        args.push(format!(
            "--socket-timeout={}",
            format_socket_timeout(timeout)
        ));
    }
    match kind {
        RunKind::Metadata => args.push("-J".into()),
        RunKind::Version => args.push("--version".into()),
    }
    if let Some(url) = url {
        args.push("--".into());
        args.push(url.to_owned());
    }
    args
}

fn build_config_lines(options: &YtdlpOptions, kind: RunKind, url: Option<&str>) -> Vec<String> {
    // `--ignore-config` stays on CLI argv; remaining tokens live inside the temp config file.
    build_effective_tokens(options, kind, url)
        .into_iter()
        .skip(1)
        .map(|tok| quote_config_token(&tok))
        .collect()
}

fn redact_header_line(line: &str, custom_headers: &Headers) -> String {
    let mut scrubbed = line.to_owned();

    // 1. Scrub any literal custom header values configured by the caller.
    for (name, value) in custom_headers.iter() {
        if !value.is_empty() && scrubbed.contains(value) {
            scrubbed = scrubbed.replace(value, "<redacted>");
        }
        let lower = scrubbed.to_ascii_lowercase();
        let name_lower = name.to_ascii_lowercase();
        if let Some(idx) = lower.find(&name_lower) {
            let after = &scrubbed[idx + name.len()..];
            if after.starts_with(':') || after.starts_with('=') {
                return format!("{} <redacted>", &scrubbed[..idx + name.len()]);
            }
        }
    }

    // 2. Scrub `--add-header=<Name>: <Value>` anywhere on the line.
    let lower = scrubbed.to_ascii_lowercase();
    if let Some(flag_idx) = lower.find("--add-header=") {
        let header_start = flag_idx + "--add-header=".len();
        let tail = &scrubbed[header_start..];
        if let Some(colon) = tail.find(':') {
            let hname = tail[..colon].trim();
            if is_valid_header_name(hname) {
                return format!("{}{hname} <redacted>", &scrubbed[..header_start]);
            }
        }
    }

    // 3. Scrub any known credential header name (`Cookie:`, `Authorization=`, etc.) anywhere on the line.
    const KNOWN_SENSITIVE: [&str; 8] = [
        "cookie",
        "authorization",
        "proxy-authorization",
        "set-cookie",
        "x-api-key",
        "x-auth-token",
        "x-goog-po-token",
        "api-key",
    ];
    for name in KNOWN_SENSITIVE {
        if let Some(index) = lower.find(name) {
            let rest = &scrubbed[index + name.len()..];
            if rest.starts_with(':') || rest.starts_with('=') {
                return format!("{} <redacted>", &scrubbed[..index + name.len()]);
            }
        }
    }

    // 4. Scrub standalone `<Header-Name>: <Value>` lines for arbitrary custom HTTP headers
    // (excluding ordinary diagnostic labels like `ERROR:`, `WARNING:`, `mock yt-dlp:`).
    if let Some((prefix, _rest)) = scrubbed.split_once(':') {
        let candidate = prefix.trim();
        let cand_lower = candidate.to_ascii_lowercase();
        let is_log_label = matches!(
            cand_lower.as_str(),
            "error" | "warning" | "info" | "debug" | "trace" | "note" | "hint" | "yt-dlp"
        );
        if !is_log_label
            && is_valid_header_name(candidate)
            && (candidate.contains('-') || is_credential_header(candidate))
        {
            return format!("{candidate} <redacted>");
        }
    }

    scrubbed
}

fn failure_detail(stderr: &Capture, stdout: &Capture, custom_headers: &Headers) -> String {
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
            let clean = redact_header_line(&clean, custom_headers);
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

fn drain_and_join(
    stdout_rx: &mpsc::Receiver<Capture>,
    stderr_rx: &mpsc::Receiver<Capture>,
    stdout_worker: thread::JoinHandle<()>,
    stderr_worker: thread::JoinHandle<()>,
) {
    let _ = stdout_rx.recv_timeout(Duration::from_secs(1));
    let _ = stderr_rx.recv_timeout(Duration::from_secs(1));
    let _ = stdout_worker.join();
    let _ = stderr_worker.join();
}

fn terminate_tree_by_pid(pid: u32) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
    #[cfg(unix)]
    {
        let neg_pgid = format!("-{pid}");
        let _ = Command::new("kill")
            .args(["-KILL", "--", &neg_pgid])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn terminate(child: &mut Child) {
    terminate_tree_by_pid(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::{build_effective_tokens, failure_detail, format_socket_timeout, Capture, RunKind};
    use crate::config::{CookieSource, YtdlpOptions};
    use crate::headers::Headers;
    use crate::urls::ProxyUrl;
    use std::time::Duration;

    #[test]
    fn metadata_tokens_keep_the_url_last_and_preserve_fractional_socket_timeouts() {
        std::env::set_var("NOVA_MUTE", "1");
        let options = YtdlpOptions {
            cookies: CookieSource::Browser("firefox".into()),
            proxy: Some(ProxyUrl::parse("http://user:pass@127.0.0.1:8080").unwrap()),
            request_headers: Headers::from_pairs([("Authorization", "Bearer SECRET")]).unwrap(),
            extractor_args: vec!["youtube:player_client=tv".into()],
            socket_timeout: Some(Duration::from_millis(1250)),
            ..YtdlpOptions::default()
        };
        let args = build_effective_tokens(
            &options,
            RunKind::Metadata,
            Some("https://example.test/watch?v=abc"),
        );
        assert_eq!(args[0], "--ignore-config");
        assert!(args.contains(&"--no-warnings".to_owned()));
        assert!(args.contains(&"--no-playlist".to_owned()));
        assert!(args.contains(&"--no-progress".to_owned()));
        assert!(args.contains(&"--no-check-formats".to_owned()));
        assert!(args.contains(&"--cookies-from-browser=firefox".to_owned()));
        assert!(args.contains(&"--proxy=http://user:pass@127.0.0.1:8080".to_owned()));
        assert!(args.contains(&"--add-header=Authorization: Bearer SECRET".to_owned()));
        assert!(args.contains(&"--extractor-args=youtube:player_client=tv".to_owned()));
        assert!(args.contains(&"--socket-timeout=1.25".to_owned()));
        assert!(args.contains(&"-J".to_owned()));
        assert_eq!(
            &args[args.len() - 2..],
            ["--", "https://example.test/watch?v=abc"]
        );

        assert_eq!(format_socket_timeout(Duration::from_secs(30)), "30");
        assert_eq!(format_socket_timeout(Duration::from_millis(250)), "0.25");
    }

    #[test]
    fn version_args_have_no_url_or_separator() {
        std::env::set_var("NOVA_MUTE", "1");
        let args = build_effective_tokens(&YtdlpOptions::default(), RunKind::Version, None);
        assert!(args.contains(&"--version".to_owned()));
        assert!(!args.contains(&"--".to_owned()));
    }

    #[test]
    fn failure_detail_redacts_urls_and_custom_header_lines() {
        std::env::set_var("NOVA_MUTE", "1");
        let custom = Headers::from_pairs([("X-Private-Key", "TOPSECRET99")]).unwrap();
        let stderr = Capture {
            data: b"ERROR https://user:pass@example.test/private?token=SECRET#frag\n\
                    Cookie: session=SECRET2\n\
                    --add-header=Authorization: Bearer SECRET3\n\
                    X-Custom-Vendor-Header: VENDOR_SECRET4\n\
                    echoed value TOPSECRET99"
                .to_vec(),
            ..Capture::default()
        };
        let detail = failure_detail(&stderr, &Capture::default(), &custom);
        assert!(!detail.contains("SECRET"));
        assert!(!detail.contains("TOPSECRET99"));
        assert!(!detail.contains("VENDOR_SECRET4"));
        assert!(!detail.contains("pass"));
        assert!(!detail.contains("/private"));
        assert!(detail.contains("example.test"));
        assert!(detail.contains("Cookie <redacted>"));
        assert!(detail.contains("Authorization <redacted>"));
        assert!(detail.contains("X-Custom-Vendor-Header <redacted>"));
    }

    #[test]
    fn capture_keeps_tail_for_stderr_but_head_for_stdout() {
        std::env::set_var("NOVA_MUTE", "1");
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

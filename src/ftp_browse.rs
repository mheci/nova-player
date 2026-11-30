//! UI-free FTP directory listing with a scriptable control seam.
//!
//! A validated `ftp://` URL is split into host, port, userinfo and path through
//! [`crate::net_webdav`]. [`ControlTransport`] is the only I/O seam: it receives
//! one raw command line and returns the control reply plus the bytes read from
//! the passive data channel, so tests use a canned script and no sockets exist
//! here. Listing is bounded and sorted directories-first; symlinks and hidden
//! names are dropped. FTPS and SFTP return a typed unsupported error instead of
//! a silent plaintext downgrade. There is no UI, playback or credential logging.

use std::fmt;
use std::time::{Duration, Instant};

use crate::net_webdav::{NetScheme, NetUrl};

pub const DEFAULT_MAX_ENTRIES: usize = 10_000;
pub const DEFAULT_MAX_LINE_LEN: usize = 4096;
pub const DEFAULT_MAX_LIST_LINES: usize = 10_000;
pub const DEFAULT_MAX_DATA_BYTES: usize = 1024 * 1024;
pub const DEFAULT_MAX_RESPONSE_LINES: usize = 64;
pub const DEFAULT_MAX_RESPONSE_LEN: usize = 16 * 1024;
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

const MAX_CREDENTIAL_LEN: usize = 512;
const MAX_PATH_LEN: usize = 4096;
const MAX_NAME_LEN: usize = 1024;

/// Bounds for one listing session. Exceeding a bound is an error, never truncation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FtpLimits {
    pub max_entries: usize,
    pub max_line_len: usize,
    pub max_list_lines: usize,
    pub max_data_bytes: usize,
    pub max_response_lines: usize,
    pub max_response_len: usize,
    pub timeout: Duration,
}

impl Default for FtpLimits {
    fn default() -> Self {
        Self {
            max_entries: DEFAULT_MAX_ENTRIES,
            max_line_len: DEFAULT_MAX_LINE_LEN,
            max_list_lines: DEFAULT_MAX_LIST_LINES,
            max_data_bytes: DEFAULT_MAX_DATA_BYTES,
            max_response_lines: DEFAULT_MAX_RESPONSE_LINES,
            max_response_len: DEFAULT_MAX_RESPONSE_LEN,
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FtpErrorKind {
    InvalidUrl,
    Unsupported,
    Timeout,
    Transport,
    Protocol,
    AccessDenied,
    TooLarge,
    Transient,
    Permanent,
}

/// Safe, static failures: server text, URLs and credentials are never echoed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FtpError {
    pub kind: FtpErrorKind,
    pub message: &'static str,
}

impl FtpError {
    const fn new(kind: FtpErrorKind, message: &'static str) -> Self {
        Self { kind, message }
    }
}

fn invalid_url() -> FtpError {
    FtpError::new(FtpErrorKind::InvalidUrl, "invalid or unsupported FTP URL")
}

fn unsupported(message: &'static str) -> FtpError {
    FtpError::new(FtpErrorKind::Unsupported, message)
}

fn timeout() -> FtpError {
    FtpError::new(FtpErrorKind::Timeout, "FTP operation timed out")
}

fn protocol(message: &'static str) -> FtpError {
    FtpError::new(FtpErrorKind::Protocol, message)
}

fn too_large(message: &'static str) -> FtpError {
    FtpError::new(FtpErrorKind::TooLarge, message)
}

fn access_denied() -> FtpError {
    FtpError::new(
        FtpErrorKind::AccessDenied,
        "the FTP server denied access to this location",
    )
}

fn transient() -> FtpError {
    FtpError::new(
        FtpErrorKind::Transient,
        "the FTP server returned a temporary failure",
    )
}

fn permanent() -> FtpError {
    FtpError::new(
        FtpErrorKind::Permanent,
        "the FTP server rejected the request",
    )
}

impl fmt::Display for FtpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message)
    }
}

impl std::error::Error for FtpError {}

/// Safe parts of a validated FTP URL. Never holds userinfo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FtpTarget {
    pub host: String,
    pub port: u16,
    pub path: String,
}

/// Login credentials, kept out of every `Debug` and error surface.
#[derive(Clone, PartialEq, Eq)]
pub struct Credentials {
    user: String,
    password: String,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Credentials(<redacted>)")
    }
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(text: &str) -> Result<String, FtpError> {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return Err(invalid_url());
            }
            let high = hex_value(bytes[index + 1]).ok_or_else(invalid_url)?;
            let low = hex_value(bytes[index + 2]).ok_or_else(invalid_url)?;
            decoded.push(high * 16 + low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).map_err(|_| invalid_url())
}

/// Decoded absolute path with no `.`/`..` segments and no command separators.
fn normalize_path(decoded: &str) -> Result<String, FtpError> {
    if decoded.is_empty() {
        return Ok("/".to_owned());
    }
    if !decoded.starts_with('/')
        || decoded.len() > MAX_PATH_LEN
        || decoded
            .chars()
            .any(|ch| ch.is_control() || ch == '\\' || ch == '?' || ch == '#')
    {
        return Err(invalid_url());
    }
    let mut segments = Vec::new();
    for segment in decoded.split('/').filter(|part| !part.is_empty()) {
        if segment == "." || segment == ".." {
            return Err(invalid_url());
        }
        segments.push(segment);
    }
    Ok(format!("/{}", segments.join("/")))
}

fn validate_credential(value: &str, allow_empty: bool) -> Result<(), FtpError> {
    if (value.is_empty() && !allow_empty)
        || value.len() > MAX_CREDENTIAL_LEN
        || value.chars().any(|ch| ch.is_control() || ch == '\0')
    {
        return Err(invalid_url());
    }
    Ok(())
}

/// Validate and split an FTP URL. FTPS/SFTP are rejected before credentials are read.
pub fn parse_target(input: &str) -> Result<(FtpTarget, Credentials), FtpError> {
    let url = NetUrl::parse(input).map_err(|_| invalid_url())?;
    match url.scheme() {
        NetScheme::Ftp => {}
        NetScheme::Ftps => {
            return Err(unsupported(
                "FTPS needs explicit TLS, which is unavailable without a TLS dependency; refusing to downgrade to plain FTP",
            ));
        }
        NetScheme::Sftp => {
            return Err(unsupported(
                "SFTP needs an SSH/SFTP dependency, which is unavailable in this build",
            ));
        }
        _ => return Err(invalid_url()),
    }

    let path = normalize_path(&percent_decode(url.path())?)?;
    let target = FtpTarget {
        host: url.host().to_owned(),
        port: url.port().unwrap_or(21),
        path,
    };

    let (user, password) = match url.userinfo() {
        Some(info) => {
            let (user, password) = info.split_once(':').unwrap_or((info, ""));
            (percent_decode(user)?, percent_decode(password)?)
        }
        None => ("anonymous".to_owned(), "anonymous@".to_owned()),
    };
    validate_credential(&user, false)?;
    validate_credential(&password, true)?;
    Ok((target, Credentials { user, password }))
}

/// One raw control reply and the bytes read from the matched data channel.
/// `raw` may contain several replies (for example `150` then `226`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FtpResponse {
    pub raw: String,
    pub data: Vec<u8>,
}

/// The only I/O seam. `send("")` reads the greeting without writing a command;
/// for LIST/NLST the implementation uses the last negotiated passive endpoint
/// and returns the data-channel bytes in [`FtpResponse::data`]. Implementations
/// must honour `deadline` and return [`FtpErrorKind::Timeout`] when it passes.
pub trait ControlTransport {
    fn send(&self, command: &str, deadline: Instant) -> Result<FtpResponse, FtpError>;
}

#[derive(Debug)]
struct Reply {
    code: u16,
    lines: Vec<String>,
}

impl Reply {
    fn text(&self) -> &str {
        let first = &self.lines[0];
        if first.len() > 4 {
            &first[4..]
        } else {
            ""
        }
    }
}

fn parse_replies(raw: &str, limits: &FtpLimits) -> Result<Vec<Reply>, FtpError> {
    if raw.len() > limits.max_response_len {
        return Err(too_large("FTP reply is too large"));
    }
    let mut replies = Vec::new();
    let mut open: Option<Reply> = None;
    let mut line_count = 0;
    for line in raw.lines() {
        line_count += 1;
        if line_count > limits.max_response_lines {
            return Err(too_large("FTP reply has too many lines"));
        }
        if line.len() > limits.max_line_len {
            return Err(too_large("FTP reply line is too long"));
        }
        let bytes = line.as_bytes();
        if bytes.len() < 3 || !bytes[..3].iter().all(u8::is_ascii_digit) {
            return Err(protocol("malformed FTP reply"));
        }
        let code = u16::from(bytes[0] - b'0') * 100
            + u16::from(bytes[1] - b'0') * 10
            + u16::from(bytes[2] - b'0');
        let terminal = match bytes.get(3) {
            None | Some(b' ') => true,
            Some(b'-') => false,
            _ => return Err(protocol("malformed FTP reply")),
        };
        match open.as_mut() {
            Some(reply) => {
                if reply.code != code {
                    return Err(protocol("mismatched multiline FTP reply"));
                }
                reply.lines.push(line.to_owned());
                if terminal {
                    replies.push(open.take().expect("open reply was matched"));
                }
            }
            None => {
                let reply = Reply {
                    code,
                    lines: vec![line.to_owned()],
                };
                if terminal {
                    replies.push(reply);
                } else {
                    open = Some(reply);
                }
            }
        }
    }
    if open.is_some() {
        return Err(protocol("unterminated multiline FTP reply"));
    }
    if replies.is_empty() {
        return Err(protocol("empty FTP reply"));
    }
    Ok(replies)
}

fn code_error(code: u16) -> FtpError {
    match code / 100 {
        1 => protocol("unexpected preliminary FTP reply"),
        3 => protocol("unexpected FTP continuation reply"),
        4 => transient(),
        5 if matches!(code, 530 | 532 | 550) => access_denied(),
        5 => permanent(),
        _ => protocol("unexpected FTP reply"),
    }
}

/// Check the final reply of a command against the codes the flow allows.
fn expect<'a>(replies: &'a [Reply], allowed: &[u16]) -> Result<&'a Reply, FtpError> {
    let last = replies.last().expect("parse_replies returned at least one");
    if allowed.contains(&last.code) {
        Ok(last)
    } else {
        Err(code_error(last.code))
    }
}

fn check_deadline(deadline: Instant) -> Result<(), FtpError> {
    if Instant::now() >= deadline {
        Err(timeout())
    } else {
        Ok(())
    }
}

fn send<T: ControlTransport>(
    transport: &T,
    command: &str,
    limits: &FtpLimits,
    deadline: Instant,
) -> Result<Vec<Reply>, FtpError> {
    check_deadline(deadline)?;
    let response = transport.send(command, deadline)?;
    parse_replies(&response.raw, limits)
}

fn parse_pwd(reply: &Reply) -> Option<String> {
    let start = reply.text().find('"')?;
    let chars = reply.text()[start + 1..].chars().collect::<Vec<_>>();
    let mut path = String::new();
    let mut index = 0;
    while index < chars.len() {
        match chars[index] {
            '"' if chars.get(index + 1) == Some(&'"') => {
                path.push('"');
                index += 2;
            }
            '"' => break,
            ch => {
                path.push(ch);
                index += 1;
            }
        }
    }
    normalize_path(&path).ok()
}

fn parse_passive_port(replies: &[Reply], extended: bool) -> Result<u16, FtpError> {
    let text = replies
        .last()
        .expect("parse_replies returned at least one")
        .text();
    let start = text
        .find('(')
        .ok_or_else(|| protocol("malformed passive reply"))?;
    let end = text[start + 1..]
        .find(')')
        .ok_or_else(|| protocol("malformed passive reply"))?
        + start
        + 1;
    let inner = &text[start + 1..end];
    let port = if extended {
        let delimiter = inner
            .chars()
            .next()
            .ok_or_else(|| protocol("malformed passive reply"))?;
        let field = inner
            .split(delimiter)
            .nth(3)
            .ok_or_else(|| protocol("malformed passive reply"))?;
        field
            .parse::<u16>()
            .map_err(|_| protocol("malformed passive port"))?
    } else {
        let fields = inner.split(',').collect::<Vec<_>>();
        if fields.len() != 6 {
            return Err(protocol("malformed passive reply"));
        }
        let high = fields[4]
            .parse::<u16>()
            .map_err(|_| protocol("malformed passive port"))?;
        let low = fields[5]
            .parse::<u16>()
            .map_err(|_| protocol("malformed passive port"))?;
        if high > 255 || low > 255 {
            return Err(protocol("malformed passive port"));
        }
        high * 256 + low
    };
    if port == 0 {
        return Err(protocol("malformed passive port"));
    }
    Ok(port)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FtpEntryKind {
    Directory,
    File,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FtpEntry {
    pub name: String,
    pub kind: FtpEntryKind,
    pub size: Option<u64>,
}

fn make_entry(name: &str, kind: FtpEntryKind, size: Option<u64>) -> Option<FtpEntry> {
    if name.is_empty()
        || name.len() > MAX_NAME_LEN
        || name.starts_with('.')
        || name.contains(['/', '\\'])
        || name.chars().any(|ch| ch.is_control())
    {
        return None;
    }
    Some(FtpEntry {
        name: name.to_owned(),
        kind,
        size,
    })
}

fn next_token(rest: &str) -> Option<(&str, &str)> {
    let trimmed = rest.trim_start();
    if trimmed.is_empty() {
        return None;
    }
    let end = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
    Some((&trimmed[..end], &trimmed[end..]))
}

fn is_dos_date(token: &str) -> bool {
    let bytes = token.as_bytes();
    let digits = |part: &[u8]| part.iter().all(u8::is_ascii_digit);
    (bytes.len() == 8 || bytes.len() == 10)
        && bytes[2] == b'-'
        && bytes[5] == b'-'
        && digits(&bytes[..2])
        && digits(&bytes[3..5])
        && digits(&bytes[6..])
}

fn is_dos_time(token: &str) -> bool {
    let bytes = token.as_bytes();
    bytes.len() >= 5
        && bytes[0].is_ascii_digit()
        && bytes[1].is_ascii_digit()
        && bytes[2] == b':'
        && bytes[3].is_ascii_digit()
        && bytes[4].is_ascii_digit()
        && (bytes.len() == 5
            || token[5..].eq_ignore_ascii_case("am")
            || token[5..].eq_ignore_ascii_case("pm"))
}

fn parse_unix_line(permissions: &str, rest: &str) -> Option<FtpEntry> {
    let kind = match permissions.as_bytes()[0] {
        b'd' => FtpEntryKind::Directory,
        b'-' => FtpEntryKind::File,
        // Links and special files are never entered or offered for playback.
        _ => return None,
    };
    let mut fields = [""; 7];
    let mut tail = rest;
    for field in &mut fields {
        let (token, after) = next_token(tail)?;
        *field = token;
        tail = after;
    }
    if fields[4].is_empty() || fields[5].is_empty() || fields[6].is_empty() {
        return None;
    }
    let size = fields[3].parse::<u64>().ok();
    make_entry(tail.trim(), kind, size)
}

fn parse_dos_line(rest: &str) -> Option<FtpEntry> {
    let (time, after_time) = next_token(rest)?;
    if !is_dos_time(time) {
        return None;
    }
    let (marker, after_marker) = next_token(after_time)?;
    let (kind, size) = if marker.eq_ignore_ascii_case("<DIR>") {
        (FtpEntryKind::Directory, None)
    } else if marker.starts_with('<') {
        // <SYMLINKD>, <JUNCTION> and other reparse points are rejected.
        return None;
    } else {
        (FtpEntryKind::File, Some(marker.parse::<u64>().ok()?))
    };
    make_entry(after_marker.trim(), kind, size)
}

fn parse_list_line(line: &str) -> Option<FtpEntry> {
    let (first, rest) = next_token(line)?;
    let unix_permissions = first.len() == 10
        && matches!(
            first.as_bytes()[0],
            b'-' | b'd' | b'l' | b'b' | b'c' | b'p' | b's'
        )
        && first[1..]
            .bytes()
            .all(|byte| matches!(byte, b'-' | b'r' | b'w' | b'x' | b's' | b't' | b'S' | b'T'));
    if unix_permissions {
        parse_unix_line(first, rest)
    } else if is_dos_date(first) {
        parse_dos_line(rest)
    } else {
        None
    }
}

fn sort_entries(entries: &mut [FtpEntry]) {
    entries.sort_by(|a, b| {
        (a.kind != FtpEntryKind::Directory)
            .cmp(&(b.kind != FtpEntryKind::Directory))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });
}

fn parse_listing(data: &[u8], limits: &FtpLimits) -> Result<Vec<FtpEntry>, FtpError> {
    if data.len() > limits.max_data_bytes {
        return Err(too_large("FTP listing is too large"));
    }
    let text = std::str::from_utf8(data).map_err(|_| protocol("FTP listing is not UTF-8"))?;
    collect_entries(text, limits, false)
}

fn parse_nlst(data: &[u8], limits: &FtpLimits) -> Result<Vec<FtpEntry>, FtpError> {
    if data.len() > limits.max_data_bytes {
        return Err(too_large("FTP listing is too large"));
    }
    let text = std::str::from_utf8(data).map_err(|_| protocol("FTP listing is not UTF-8"))?;
    collect_entries(text, limits, true)
}

fn collect_entries(
    text: &str,
    limits: &FtpLimits,
    names_only: bool,
) -> Result<Vec<FtpEntry>, FtpError> {
    let mut entries = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if index >= limits.max_list_lines {
            return Err(too_large("FTP listing has too many lines"));
        }
        if line.len() > limits.max_line_len {
            return Err(too_large("FTP listing line is too long"));
        }
        let entry = if names_only {
            make_entry(line.trim(), FtpEntryKind::File, None)
        } else {
            parse_list_line(line)
        };
        if let Some(entry) = entry {
            if entries.len() >= limits.max_entries {
                return Err(too_large("FTP directory has too many entries"));
            }
            entries.push(entry);
        }
    }
    sort_entries(&mut entries);
    Ok(entries)
}

/// One completed directory listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FtpListing {
    pub current_dir: String,
    pub entries: Vec<FtpEntry>,
}

fn check_preliminary(replies: &[Reply]) -> Result<(), FtpError> {
    if replies[..replies.len() - 1]
        .iter()
        .any(|reply| reply.code / 100 != 1)
    {
        return Err(protocol("unexpected FTP reply before listing data"));
    }
    Ok(())
}

fn list_path<T: ControlTransport>(
    transport: &T,
    credentials: &Credentials,
    path: &str,
    limits: &FtpLimits,
) -> Result<FtpListing, FtpError> {
    let deadline = Instant::now()
        .checked_add(limits.timeout)
        .ok_or_else(timeout)?;
    check_deadline(deadline)?;

    expect(&send(transport, "", limits, deadline)?, &[220])?;
    let user_code = expect(
        &send(
            transport,
            &format!("USER {}", credentials.user),
            limits,
            deadline,
        )?,
        &[230, 331],
    )?
    .code;
    if user_code == 331 {
        expect(
            &send(
                transport,
                &format!("PASS {}", credentials.password),
                limits,
                deadline,
            )?,
            &[230],
        )?;
    }
    expect(&send(transport, "TYPE I", limits, deadline)?, &[200])?;

    let pwd = send(transport, "PWD", limits, deadline)?;
    let pwd_reply = expect(&pwd, &[257])?;
    let mut current_dir = parse_pwd(pwd_reply).unwrap_or_else(|| path.to_owned());

    if path != "/" {
        expect(
            &send(transport, &format!("CWD {path}"), limits, deadline)?,
            &[250],
        )?;
        current_dir = path.to_owned();
    }

    let epsv = send(transport, "EPSV", limits, deadline)?;
    if expect(&epsv, &[229, 500, 501, 502, 524])?.code == 229 {
        // A real transport uses this port for the data channel; the seam carries
        // the bytes in `FtpResponse::data`.
        let _ = parse_passive_port(&epsv, true)?;
    } else {
        let pasv = send(transport, "PASV", limits, deadline)?;
        expect(&pasv, &[227])?;
        let _ = parse_passive_port(&pasv, false)?;
    }

    check_deadline(deadline)?;
    let list = transport.send("LIST", deadline)?;
    let replies = parse_replies(&list.raw, limits)?;
    let list_code = replies
        .last()
        .expect("parse_replies returned at least one")
        .code;
    let (data, names_only) = if matches!(list_code, 500 | 501 | 502 | 504) {
        let nlst = transport.send("NLST", deadline)?;
        let nlst_replies = parse_replies(&nlst.raw, limits)?;
        expect(&nlst_replies, &[200, 226])?;
        check_preliminary(&nlst_replies)?;
        (nlst.data, true)
    } else {
        expect(&replies, &[200, 226])?;
        check_preliminary(&replies)?;
        (list.data, false)
    };
    let entries = if names_only {
        parse_nlst(&data, limits)?
    } else {
        parse_listing(&data, limits)?
    };

    // Cleanup is best effort: a failed QUIT must not discard a good listing.
    let _ = transport.send("QUIT", deadline);
    Ok(FtpListing {
        current_dir,
        entries,
    })
}

/// List one FTP directory with a scripted transport.
pub fn list_directory<T: ControlTransport>(
    url: &str,
    transport: &T,
    limits: FtpLimits,
) -> Result<FtpListing, FtpError> {
    let (target, credentials) = parse_target(url)?;
    list_path(transport, &credentials, &target.path, &limits)
}

fn join_path(base: &str, name: &str) -> String {
    if base == "/" {
        format!("/{name}")
    } else {
        format!("{base}/{name}")
    }
}

fn parent_path(path: &str) -> String {
    path.rsplit_once('/')
        .map_or_else(|| "/".to_owned(), |(parent, _)| parent.to_owned())
}

/// Session state for browsing one FTP share. Each navigation runs one bounded
/// control session; a transport may reuse its underlying connection.
pub struct FtpBrowser<T: ControlTransport> {
    transport: T,
    target: FtpTarget,
    credentials: Credentials,
    limits: FtpLimits,
    root_dir: String,
    current_dir: String,
    entries: Vec<FtpEntry>,
}

impl<T: ControlTransport> fmt::Debug for FtpBrowser<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FtpBrowser")
            .field("host", &self.target.host)
            .field("port", &self.target.port)
            .field("root_dir", &self.root_dir)
            .field("current_dir", &self.current_dir)
            .field("entries", &self.entries)
            .finish_non_exhaustive()
    }
}

impl<T: ControlTransport> FtpBrowser<T> {
    pub fn open(url: &str, transport: T, limits: FtpLimits) -> Result<Self, FtpError> {
        let (target, credentials) = parse_target(url)?;
        let listing = list_path(&transport, &credentials, &target.path, &limits)?;
        let root_dir = target.path.clone();
        Ok(Self {
            transport,
            target,
            credentials,
            limits,
            root_dir,
            current_dir: listing.current_dir,
            entries: listing.entries,
        })
    }

    pub fn host(&self) -> &str {
        &self.target.host
    }

    pub fn port(&self) -> u16 {
        self.target.port
    }

    pub fn root_dir(&self) -> &str {
        &self.root_dir
    }

    pub fn current_dir(&self) -> &str {
        &self.current_dir
    }

    pub fn entries(&self) -> &[FtpEntry] {
        &self.entries
    }

    /// Enter a listed directory by name. Files and unknown names are no-ops.
    pub fn enter(&mut self, name: &str) -> Result<(), FtpError> {
        if !self
            .entries
            .iter()
            .any(|entry| entry.kind == FtpEntryKind::Directory && entry.name == name)
        {
            return Ok(());
        }
        if name.len() > MAX_NAME_LEN
            || name.starts_with('.')
            || name.contains(['/', '\\'])
            || name.chars().any(|ch| ch.is_control())
        {
            return Err(invalid_url());
        }
        self.goto(&join_path(&self.current_dir, name))
    }

    pub fn go_up(&mut self) -> Result<(), FtpError> {
        if self.current_dir == "/" {
            return Ok(());
        }
        self.goto(&parent_path(&self.current_dir))
    }

    fn goto(&mut self, path: &str) -> Result<(), FtpError> {
        let listing = list_path(&self.transport, &self.credentials, path, &self.limits)?;
        self.current_dir = listing.current_dir;
        self.entries = listing.entries;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    struct Step {
        reply: &'static str,
        data: Vec<u8>,
        error: Option<FtpError>,
    }

    impl Step {
        fn reply(text: &'static str) -> Self {
            Self {
                reply: text,
                data: Vec::new(),
                error: None,
            }
        }

        fn list(text: &'static str, data: &[u8]) -> Self {
            Self {
                reply: text,
                data: data.to_vec(),
                error: None,
            }
        }

        fn fails(error: FtpError) -> Self {
            Self {
                reply: "",
                data: Vec::new(),
                error: Some(error),
            }
        }
    }

    #[derive(Default)]
    struct ScriptedTransport {
        steps: RefCell<VecDeque<Step>>,
        commands: RefCell<Vec<String>>,
    }

    impl ScriptedTransport {
        fn new(steps: Vec<Step>) -> Self {
            Self {
                steps: RefCell::new(steps.into()),
                commands: RefCell::new(Vec::new()),
            }
        }

        fn commands(&self) -> Vec<String> {
            self.commands.borrow().clone()
        }
    }

    impl ControlTransport for ScriptedTransport {
        fn send(&self, command: &str, _deadline: Instant) -> Result<FtpResponse, FtpError> {
            self.commands.borrow_mut().push(command.to_owned());
            let step = self
                .steps
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| Step::reply("500 unexpected script step"));
            if let Some(error) = step.error {
                return Err(error);
            }
            Ok(FtpResponse {
                raw: step.reply.to_owned(),
                data: step.data,
            })
        }
    }

    fn login() -> Vec<Step> {
        vec![
            Step::reply("220 ready\r\n"),
            Step::reply("331 password please\r\n"),
            Step::reply("230 logged in\r\n"),
            Step::reply("200 type set\r\n"),
            Step::reply("257 \"/\" is the current directory\r\n"),
        ]
    }

    fn passive() -> Vec<Step> {
        vec![Step::reply(
            "229 Entering Extended Passive Mode (|||4242|)\r\n",
        )]
    }

    fn quit() -> Vec<Step> {
        vec![Step::reply("221 goodbye\r\n")]
    }

    fn script(mut steps: Vec<Step>) -> Vec<Step> {
        steps.extend(passive());
        steps
    }

    fn with_quit(mut steps: Vec<Step>) -> Vec<Step> {
        steps.extend(quit());
        steps
    }

    const UNIX_LISTING: &[u8] = b"-rw-r--r-- 1 alice staff 1234 Jun 03 12:05 movie one.mkv\r\n\
drwxr-xr-x 2 alice staff 4096 Jun 03 11:00 Shows\r\n\
lrwxrwxrwx 1 alice staff 4 Jun 03 11:00 linked -> Shows\r\n\
-rw-r--r-- 1 alice staff 9 Jun 03 11:00 .hidden.mkv\r\n\
total 2\r\n";

    fn summary(entries: &[FtpEntry]) -> Vec<(&str, FtpEntryKind, Option<u64>)> {
        entries
            .iter()
            .map(|entry| (entry.name.as_str(), entry.kind, entry.size))
            .collect()
    }

    #[test]
    fn login_and_unix_listing_are_scriptable_without_sockets() {
        let mut steps = script(login());
        steps.push(Step::list(
            "150 opening data connection\r\n226 transfer complete\r\n",
            UNIX_LISTING,
        ));
        let transport = ScriptedTransport::new(with_quit(steps));

        let browser = FtpBrowser::open(
            "ftp://alice:s3cr3t@example.test:2121/",
            transport,
            FtpLimits::default(),
        )
        .unwrap();
        assert_eq!(browser.host(), "example.test");
        assert_eq!(browser.port(), 2121);
        assert_eq!(browser.current_dir(), "/");
        assert_eq!(
            summary(browser.entries()),
            vec![
                ("Shows", FtpEntryKind::Directory, Some(4096)),
                ("movie one.mkv", FtpEntryKind::File, Some(1234)),
            ]
        );
        let debug = format!("{browser:?}");
        assert!(!debug.contains("alice") && !debug.contains("s3cr3t"));
    }

    #[test]
    fn control_commands_follow_the_login_and_listing_flow() {
        let mut steps = script(login());
        steps.push(Step::list("226 done\r\n", UNIX_LISTING));
        let transport = ScriptedTransport::new(with_quit(steps));
        list_directory(
            "ftp://alice:s3cr3t@example.test/",
            &transport,
            FtpLimits::default(),
        )
        .unwrap();
        assert_eq!(
            transport.commands(),
            vec![
                "",
                "USER alice",
                "PASS s3cr3t",
                "TYPE I",
                "PWD",
                "EPSV",
                "LIST",
                "QUIT",
            ]
        );
    }

    #[test]
    fn dos_listing_parses_names_with_spaces_and_skips_links() {
        let data = b"07-13-23  09:16PM       <DIR>          Season 1\r\n\
07-13-23  09:16PM            12345678  episode one.mkv\r\n\
07-13-23  09:16PM       <SYMLINKD>     linked\r\n";
        let mut steps = script(login());
        steps.insert(5, Step::reply("250 directory changed\r\n"));
        steps.push(Step::list("226 done\r\n", data));
        let listing = list_directory(
            "ftp://example.test/media",
            &ScriptedTransport::new(with_quit(steps)),
            FtpLimits::default(),
        )
        .unwrap();
        assert_eq!(
            summary(&listing.entries),
            vec![
                ("Season 1", FtpEntryKind::Directory, None),
                ("episode one.mkv", FtpEntryKind::File, Some(12_345_678)),
            ]
        );
    }

    #[test]
    fn nlst_fallback_lists_names_when_list_is_unsupported() {
        let mut steps = script(login());
        steps.push(Step::reply("502 LIST not implemented\r\n"));
        steps.push(Step::list(
            "150 opening\r\n226 done\r\n",
            b"a.mkv\r\nb.mkv\r\n",
        ));
        let transport = ScriptedTransport::new(with_quit(steps));
        let listing =
            list_directory("ftp://example.test/", &transport, FtpLimits::default()).unwrap();
        assert_eq!(
            summary(&listing.entries),
            vec![
                ("a.mkv", FtpEntryKind::File, None),
                ("b.mkv", FtpEntryKind::File, None),
            ]
        );
        assert!(transport.commands().contains(&"NLST".to_owned()));
    }

    #[test]
    fn nested_path_and_navigation_issue_cwd_for_each_session() {
        let mut first = script(login());
        first.insert(5, Step::reply("250 directory changed\r\n"));
        first.push(Step::list(
            "226 done\r\n",
            b"drwxr-xr-x 2 alice staff 4096 Jun 03 11:00 Season 1\r\n",
        ));
        let mut second = script(login());
        second.insert(5, Step::reply("250 directory changed\r\n"));
        second.push(Step::list(
            "226 done\r\n",
            b"-rw-r--r-- 1 alice staff 7 Jun 03 11:00 ep.mkv\r\n",
        ));
        let mut up = script(login());
        up.insert(5, Step::reply("250 directory changed\r\n"));
        up.push(Step::list("226 done\r\n", b""));

        let mut steps = with_quit(first);
        steps.extend(with_quit(second));
        steps.extend(with_quit(up));
        let mut browser = FtpBrowser::open(
            "ftp://alice:pw@example.test/media/Shows/",
            ScriptedTransport::new(steps),
            FtpLimits::default(),
        )
        .unwrap();
        assert_eq!(browser.root_dir(), "/media/Shows");
        assert_eq!(browser.current_dir(), "/media/Shows");
        assert_eq!(browser.entries()[0].name, "Season 1");

        browser.enter("Season 1").unwrap();
        assert_eq!(browser.current_dir(), "/media/Shows/Season 1");
        assert_eq!(browser.entries()[0].name, "ep.mkv");

        browser.go_up().unwrap();
        assert_eq!(browser.current_dir(), "/media/Shows");
        assert!(browser.entries().is_empty());
    }

    #[test]
    fn permission_denied_is_typed_and_credential_free() {
        let mut steps = login();
        steps.push(Step::reply("550 Permission denied\r\n"));
        let error = list_directory(
            "ftp://alice:top-secret@example.test/private/",
            &ScriptedTransport::new(steps),
            FtpLimits::default(),
        )
        .unwrap_err();
        assert_eq!(error.kind, FtpErrorKind::AccessDenied);
        assert!(!error.to_string().contains("top-secret"));
        assert!(!format!("{error:?}").contains("alice"));

        let auth_steps = vec![
            Step::reply("220 ready\r\n"),
            Step::reply("331 password please\r\n"),
            Step::reply("530 Not logged in\r\n"),
        ];
        let auth_error = list_directory(
            "ftp://alice:top-secret@example.test/",
            &ScriptedTransport::new(auth_steps),
            FtpLimits::default(),
        )
        .unwrap_err();
        assert_eq!(auth_error.kind, FtpErrorKind::AccessDenied);
    }

    #[test]
    fn timeout_is_reported_when_deadline_passes_or_transport_times_out() {
        let limits = FtpLimits {
            timeout: Duration::ZERO,
            ..FtpLimits::default()
        };
        let transport = ScriptedTransport::new(Vec::new());
        let error = list_directory("ftp://example.test/", &transport, limits).unwrap_err();
        assert_eq!(error.kind, FtpErrorKind::Timeout);
        assert!(transport.commands().is_empty());

        let mut steps = script(login());
        steps.push(Step::fails(timeout()));
        let error = list_directory(
            "ftp://example.test/",
            &ScriptedTransport::new(steps),
            FtpLimits::default(),
        )
        .unwrap_err();
        assert_eq!(error.kind, FtpErrorKind::Timeout);
    }

    #[test]
    fn malformed_listing_lines_are_skipped_and_bounds_are_errors() {
        let data = b"garbage line\r\n\
total 1\r\n\
-rw-r--r-- 1 alice staff 42 Jun 03 12:05 good.mkv\r\n\
drwxrwxrwx 1 alice staff 0 Jun 03 12:05 .hidden\r\n";
        let mut steps = script(login());
        steps.push(Step::list("226 done\r\n", data));
        let listing = list_directory(
            "ftp://example.test/",
            &ScriptedTransport::new(with_quit(steps)),
            FtpLimits::default(),
        )
        .unwrap();
        assert_eq!(
            summary(&listing.entries),
            vec![("good.mkv", FtpEntryKind::File, Some(42))]
        );

        let limits = FtpLimits {
            max_line_len: 8,
            ..FtpLimits::default()
        };
        let mut steps = script(login());
        steps.push(Step::list("226 done\r\n", data));
        let error = list_directory(
            "ftp://example.test/",
            &ScriptedTransport::new(steps),
            limits,
        )
        .unwrap_err();
        assert_eq!(error.kind, FtpErrorKind::TooLarge);

        let limits = FtpLimits {
            max_entries: 1,
            ..FtpLimits::default()
        };
        let mut steps = script(login());
        steps.push(Step::list(
            "226 done\r\n",
            b"-rw-r--r-- 1 a b 1 Jun 03 12:00 a.mkv\r\n-rw-r--r-- 1 a b 1 Jun 03 12:00 b.mkv\r\n",
        ));
        let error = list_directory(
            "ftp://example.test/",
            &ScriptedTransport::new(steps),
            limits,
        )
        .unwrap_err();
        assert_eq!(error.kind, FtpErrorKind::TooLarge);
    }

    #[test]
    fn ftps_and_sftp_are_typed_unsupported_without_downgrade() {
        for (url, expected) in [
            ("ftps://alice:top-secret@example.test/private", "TLS"),
            ("sftp://alice:top-secret@example.test/private", "SSH"),
        ] {
            let error = parse_target(url).unwrap_err();
            assert_eq!(error.kind, FtpErrorKind::Unsupported, "{url}");
            assert!(error.to_string().contains(expected));
            assert!(!error.to_string().contains("top-secret"));
            assert!(!format!("{error:?}").contains("alice"));
        }
        let transport = ScriptedTransport::new(Vec::new());
        let error =
            list_directory("ftps://example.test/", &transport, FtpLimits::default()).unwrap_err();
        assert_eq!(error.kind, FtpErrorKind::Unsupported);
        assert!(transport.commands().is_empty());
    }

    #[test]
    fn multiline_replies_and_pasv_fallback_are_handled() {
        let mut steps = login();
        steps[4] = Step::reply("257-\"/media\"\r\n257 is the current directory\r\n");
        steps.push(Step::reply("500 EPSV unsupported\r\n"));
        steps.push(Step::reply(
            "227 Entering Passive Mode (203,0,113,5,16,200)\r\n",
        ));
        steps.push(Step::list(
            "150-opening\r\n150 still opening\r\n226 done\r\n",
            b"-rw-r--r-- 1 a b 1 Jun 03 12:00 a.mkv\r\n",
        ));
        let transport = ScriptedTransport::new(with_quit(steps));
        let listing =
            list_directory("ftp://example.test/", &transport, FtpLimits::default()).unwrap();
        assert_eq!(listing.current_dir, "/media");
        assert_eq!(listing.entries[0].name, "a.mkv");
        assert!(transport.commands().contains(&"PASV".to_owned()));
    }

    #[test]
    fn ftp_reply_classes_map_to_typed_errors() {
        let mut transient_steps = login();
        transient_steps[3] = Step::reply("425 cannot set type\r\n");
        assert_eq!(
            list_directory(
                "ftp://example.test/",
                &ScriptedTransport::new(transient_steps),
                FtpLimits::default()
            )
            .unwrap_err()
            .kind,
            FtpErrorKind::Transient
        );

        let mut permanent_steps = script(login());
        permanent_steps[5] = Step::reply("522 unsupported network protocol\r\n");
        assert_eq!(
            list_directory(
                "ftp://example.test/",
                &ScriptedTransport::new(permanent_steps),
                FtpLimits::default()
            )
            .unwrap_err()
            .kind,
            FtpErrorKind::Permanent
        );

        let mut continuation_steps = login();
        continuation_steps[4] = Step::reply("350 keep going\r\n");
        assert_eq!(
            list_directory(
                "ftp://example.test/",
                &ScriptedTransport::new(continuation_steps),
                FtpLimits::default()
            )
            .unwrap_err()
            .kind,
            FtpErrorKind::Protocol
        );

        let mut preliminary_steps = login();
        preliminary_steps[4] = Step::reply("120 service ready\r\n");
        assert_eq!(
            list_directory(
                "ftp://example.test/",
                &ScriptedTransport::new(preliminary_steps),
                FtpLimits::default()
            )
            .unwrap_err()
            .kind,
            FtpErrorKind::Protocol
        );
    }

    #[test]
    fn invalid_urls_and_traversal_are_rejected() {
        for url in [
            "",
            "http://example.test/",
            "ftp://example.test/a%20b/../secret",
            "ftp://example.test/a%0d%0aUSER%20root",
            "ftp://example.test/%zz",
        ] {
            assert_eq!(
                parse_target(url).unwrap_err().kind,
                FtpErrorKind::InvalidUrl,
                "{url}"
            );
        }
        let (target, credentials) =
            parse_target("ftp://user%40corp:p%40ss@example.test:2121/media%20share").unwrap();
        assert_eq!(target.host, "example.test");
        assert_eq!(target.port, 2121);
        assert_eq!(target.path, "/media share");
        assert_eq!(credentials.user, "user@corp");
        assert_eq!(credentials.password, "p@ss");
        assert_eq!(format!("{credentials:?}"), "Credentials(<redacted>)");
    }
}

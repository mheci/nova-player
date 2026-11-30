//! Pure desktop-startup parsing: command-line/URI requests and the handoff envelope.
//!
//! Nothing here calls Win32, GPUI or another process. The window layer owns the
//! transport (a future `WM_COPYDATA` hop); this module owns validation and shape.

use std::borrow::Cow;
use std::fmt;
use std::path::PathBuf;

/// Longest accepted single request (argument or decoded URI target), in bytes.
pub const MAX_REQUEST_BYTES: usize = 16 * 1024;
/// Longest accepted handoff payload, excluding the four-byte length prefix.
pub const MAX_HANDOFF_BYTES: usize = 64 * 1024;
const HANDOFF_MAGIC: &str = "NOVA-OPEN/1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenRequest {
    LocalFile(PathBuf),
    Directory(PathBuf),
    Playlist(PathBuf),
    Magnet(String),
    HttpUrl(String),
    /// A decoded, allowlisted `nova://open?url=...` target. Nesting is rejected.
    NovaUri(Box<OpenRequest>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopError {
    EmptyRequest,
    ControlCharacter,
    OversizedPayload,
    UnsupportedScheme(String),
    InvalidHttpUrl,
    InvalidMagnet,
    InvalidNovaUri,
    InvalidPercentEncoding,
    InvalidEnvelope,
    UnsupportedEnvelopeVersion,
    UnterminatedQuote,
}

impl fmt::Display for DesktopError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyRequest => f.write_str("empty open request"),
            Self::ControlCharacter => f.write_str("control character in open request"),
            Self::OversizedPayload => f.write_str("open request exceeds the size limit"),
            Self::UnsupportedScheme(scheme) => {
                write!(f, "unsupported URI scheme: {scheme}")
            }
            Self::InvalidHttpUrl => f.write_str("invalid HTTP(S) media URL"),
            Self::InvalidMagnet => f.write_str("invalid magnet link"),
            Self::InvalidNovaUri => f.write_str("invalid nova://open URI"),
            Self::InvalidPercentEncoding => f.write_str("invalid percent-encoded URI target"),
            Self::InvalidEnvelope => f.write_str("invalid single-instance handoff envelope"),
            Self::UnsupportedEnvelopeVersion => {
                f.write_str("unsupported single-instance handoff version")
            }
            Self::UnterminatedQuote => f.write_str("unterminated quote in command line"),
        }
    }
}

impl std::error::Error for DesktopError {}

pub type Result<T> = std::result::Result<T, DesktopError>;

/// Parse already-split arguments (e.g. `env::args().skip(1)`). An argument that
/// arrives with its own surrounding quotes is unquoted before classification.
pub fn parse_argv<I, S>(args: I) -> Result<Vec<OpenRequest>>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut requests = Vec::new();
    for arg in args {
        let arg = unquote(arg.as_ref())?;
        requests.push(parse_arg(&arg)?);
    }
    if requests.is_empty() {
        return Err(DesktopError::EmptyRequest);
    }
    Ok(requests)
}

/// Parse a raw argument string with MSVC-style quoting: `" "` groups spaces,
/// `\"` is a literal quote and backslashes before a quote follow the usual
/// even/odd rule. No program name is expected at the front.
pub fn parse_command_line(line: &str) -> Result<Vec<OpenRequest>> {
    parse_argv(tokenize(line)?)
}

/// Classify one already-separated argument, URI or decoded URI target.
pub fn parse_arg(input: &str) -> Result<OpenRequest> {
    let text = input.trim();
    if text.is_empty() {
        return Err(DesktopError::EmptyRequest);
    }
    if text.chars().any(char::is_control) {
        return Err(DesktopError::ControlCharacter);
    }
    if text.len() > MAX_REQUEST_BYTES {
        return Err(DesktopError::OversizedPayload);
    }
    if let Some((scheme, _)) = scheme_of(text) {
        if scheme.eq_ignore_ascii_case("magnet") {
            validate_magnet(text)?;
            return Ok(OpenRequest::Magnet(text.to_owned()));
        }
        if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
            validate_http_url(text)?;
            return Ok(OpenRequest::HttpUrl(text.to_owned()));
        }
        if scheme.eq_ignore_ascii_case("nova") {
            return parse_nova_uri(text);
        }
        // Keep error messages bounded even for pathological arguments.
        let short = &scheme[..scheme.len().min(32)];
        return Err(DesktopError::UnsupportedScheme(short.to_owned()));
    }

    let path = PathBuf::from(text);
    if crate::player::is_playlist(&path) {
        Ok(OpenRequest::Playlist(path))
    } else if path.is_dir() || text.ends_with(['/', '\\']) {
        Ok(OpenRequest::Directory(path))
    } else {
        Ok(OpenRequest::LocalFile(path))
    }
}

/// Encode requests for a future single-instance handoff: big-endian u32 byte
/// length, then `NOVA-OPEN/1` and one tab-tagged request per UTF-8 line.
pub fn encode_handoff(requests: &[OpenRequest]) -> Result<Vec<u8>> {
    if requests.is_empty() {
        return Err(DesktopError::EmptyRequest);
    }
    let mut payload = String::from(HANDOFF_MAGIC);
    payload.push('\n');
    for request in requests {
        encode_request(request, &mut payload)?;
        payload.push('\n');
    }
    if payload.len() > MAX_HANDOFF_BYTES {
        return Err(DesktopError::OversizedPayload);
    }
    let len = u32::try_from(payload.len()).map_err(|_| DesktopError::OversizedPayload)?;
    let mut wire = Vec::with_capacity(4 + payload.len());
    wire.extend_from_slice(&len.to_be_bytes());
    wire.extend_from_slice(payload.as_bytes());
    Ok(wire)
}

/// Decode a handoff envelope. Bad lengths, versions, UTF-8 and requests are
/// rejected before any request reaches the player.
pub fn decode_handoff(wire: &[u8]) -> Result<Vec<OpenRequest>> {
    if wire.len() < 4 {
        return Err(DesktopError::InvalidEnvelope);
    }
    let declared = u32::from_be_bytes([wire[0], wire[1], wire[2], wire[3]]) as usize;
    if declared == 0 || declared > MAX_HANDOFF_BYTES {
        return Err(DesktopError::OversizedPayload);
    }
    if wire.len() != 4 + declared {
        return Err(DesktopError::InvalidEnvelope);
    }
    let payload = std::str::from_utf8(&wire[4..]).map_err(|_| DesktopError::InvalidEnvelope)?;
    let body = payload
        .strip_suffix('\n')
        .ok_or(DesktopError::InvalidEnvelope)?;
    let mut lines = body.split('\n');
    if lines.next() != Some(HANDOFF_MAGIC) {
        return Err(DesktopError::UnsupportedEnvelopeVersion);
    }
    let mut requests = Vec::new();
    for line in lines {
        requests.push(decode_request_line(line, 0)?);
    }
    if requests.is_empty() {
        return Err(DesktopError::EmptyRequest);
    }
    Ok(requests)
}

fn unquote(arg: &str) -> Result<Cow<'_, str>> {
    if arg.len() < 2 || !arg.starts_with('"') || !arg.ends_with('"') {
        return Ok(Cow::Borrowed(arg));
    }
    let inner = &arg[1..arg.len() - 1];
    if !inner.contains('"') {
        return Ok(Cow::Borrowed(inner));
    }
    Ok(Cow::Owned(inner.replace("\\\"", "\"")))
}

fn tokenize(line: &str) -> Result<Vec<String>> {
    let bytes = line.as_bytes();
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut quoted = false;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                let mut slashes = 0;
                while i + slashes < bytes.len() && bytes[i + slashes] == b'\\' {
                    slashes += 1;
                }
                let before_quote = i + slashes < bytes.len() && bytes[i + slashes] == b'"';
                if before_quote {
                    for _ in 0..slashes / 2 {
                        current.push('\\');
                    }
                    if slashes % 2 == 1 {
                        current.push('"');
                    } else {
                        quoted = !quoted;
                    }
                } else {
                    for _ in 0..slashes {
                        current.push('\\');
                    }
                }
                i += slashes;
                if before_quote {
                    i += 1;
                }
                started = true;
            }
            b'"' => {
                quoted = !quoted;
                started = true;
                i += 1;
            }
            b' ' | b'\t' if !quoted => {
                if started {
                    tokens.push(std::mem::take(&mut current));
                    started = false;
                }
                i += 1;
            }
            byte if byte < 0x20 || byte == 0x7f => return Err(DesktopError::ControlCharacter),
            _ => {
                let ch = line[i..].chars().next().expect("byte boundary");
                current.push(ch);
                i += ch.len_utf8();
                started = true;
            }
        }
    }
    if quoted {
        return Err(DesktopError::UnterminatedQuote);
    }
    if started {
        tokens.push(current);
    }
    Ok(tokens)
}

/// True URIs have a multi-letter ASCII scheme before the first colon; a single
/// letter is a Windows drive, and a slash before the colon means a local path.
fn scheme_of(text: &str) -> Option<(&str, &str)> {
    let colon = text.find(':')?;
    let scheme = &text[..colon];
    if scheme.len() < 2 || !scheme.as_bytes()[0].is_ascii_alphabetic() {
        return None;
    }
    if !scheme
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return None;
    }
    Some((scheme, &text[colon..]))
}

fn validate_http_url(url: &str) -> Result<()> {
    if url.chars().any(char::is_whitespace) {
        return Err(DesktopError::InvalidHttpUrl);
    }
    let (scheme, rest) = url.split_once("://").ok_or(DesktopError::InvalidHttpUrl)?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(DesktopError::InvalidHttpUrl);
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.rsplit('@').next().unwrap_or_default().is_empty() {
        return Err(DesktopError::InvalidHttpUrl);
    }
    Ok(())
}

fn validate_magnet(link: &str) -> Result<()> {
    let (_, rest) = link.split_once(':').ok_or(DesktopError::InvalidMagnet)?;
    if rest.is_empty() || rest.chars().any(char::is_whitespace) {
        return Err(DesktopError::InvalidMagnet);
    }
    Ok(())
}

fn parse_nova_uri(uri: &str) -> Result<OpenRequest> {
    let (scheme, rest) = uri.split_once("://").ok_or(DesktopError::InvalidNovaUri)?;
    if !scheme.eq_ignore_ascii_case("nova") {
        return Err(DesktopError::InvalidNovaUri);
    }
    let (authority_path, query) = rest.split_once('?').ok_or(DesktopError::InvalidNovaUri)?;
    let (host, path) = authority_path
        .split_once('/')
        .unwrap_or((authority_path, ""));
    if !host.eq_ignore_ascii_case("open") || !path.is_empty() {
        return Err(DesktopError::InvalidNovaUri);
    }
    let mut target = None;
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key.eq_ignore_ascii_case("url") {
            if target.is_some() {
                return Err(DesktopError::InvalidNovaUri);
            }
            target = Some(value);
        }
    }
    let decoded = percent_decode(target.ok_or(DesktopError::InvalidNovaUri)?)?;
    let inner = parse_arg(&decoded)?;
    if matches!(inner, OpenRequest::NovaUri(_)) {
        return Err(DesktopError::InvalidNovaUri);
    }
    Ok(OpenRequest::NovaUri(Box::new(inner)))
}

fn percent_decode(input: &str) -> Result<String> {
    let bytes = input.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = hex_value(
                *bytes
                    .get(i + 1)
                    .ok_or(DesktopError::InvalidPercentEncoding)?,
            )
            .ok_or(DesktopError::InvalidPercentEncoding)?;
            let lo = hex_value(
                *bytes
                    .get(i + 2)
                    .ok_or(DesktopError::InvalidPercentEncoding)?,
            )
            .ok_or(DesktopError::InvalidPercentEncoding)?;
            output.push(hi << 4 | lo);
            i += 3;
        } else {
            output.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(output).map_err(|_| DesktopError::InvalidPercentEncoding)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn encode_request(request: &OpenRequest, out: &mut String) -> Result<()> {
    let (tag, value) = match request {
        OpenRequest::LocalFile(path) => ('F', path.to_str().ok_or(DesktopError::InvalidEnvelope)?),
        OpenRequest::Directory(path) => ('D', path.to_str().ok_or(DesktopError::InvalidEnvelope)?),
        OpenRequest::Playlist(path) => ('L', path.to_str().ok_or(DesktopError::InvalidEnvelope)?),
        OpenRequest::Magnet(link) => ('M', link.as_str()),
        OpenRequest::HttpUrl(url) => ('U', url.as_str()),
        OpenRequest::NovaUri(inner) => {
            out.push_str("V\t");
            return encode_request(inner, out);
        }
    };
    if value.is_empty() {
        return Err(DesktopError::EmptyRequest);
    }
    if value.chars().any(char::is_control) {
        return Err(DesktopError::ControlCharacter);
    }
    if value.len() > MAX_REQUEST_BYTES {
        return Err(DesktopError::OversizedPayload);
    }
    out.push(tag);
    out.push('\t');
    out.push_str(value);
    Ok(())
}

fn decode_request_line(line: &str, depth: usize) -> Result<OpenRequest> {
    let (tag, value) = line.split_once('\t').ok_or(DesktopError::InvalidEnvelope)?;
    if tag == "V" {
        if depth > 0 {
            return Err(DesktopError::InvalidEnvelope);
        }
        return decode_request_line(value, depth + 1)
            .map(|inner| OpenRequest::NovaUri(Box::new(inner)));
    }
    if value.is_empty() {
        return Err(DesktopError::EmptyRequest);
    }
    if value.chars().any(char::is_control) {
        return Err(DesktopError::InvalidEnvelope);
    }
    if value.len() > MAX_REQUEST_BYTES {
        return Err(DesktopError::OversizedPayload);
    }
    match tag {
        "F" => Ok(OpenRequest::LocalFile(PathBuf::from(value))),
        "D" => Ok(OpenRequest::Directory(PathBuf::from(value))),
        "L" => Ok(OpenRequest::Playlist(PathBuf::from(value))),
        "M" => {
            validate_magnet(value)?;
            Ok(OpenRequest::Magnet(value.to_owned()))
        }
        "U" => validate_http_url(value).map(|_| OpenRequest::HttpUrl(value.to_owned())),
        _ => Err(DesktopError::InvalidEnvelope),
    }
}

/// Resolve a parsed request into the paths/URLs the player already accepts.
/// Used by both the startup caller and the future handoff receiver.
pub fn expand(request: &OpenRequest) -> Vec<PathBuf> {
    match request {
        OpenRequest::LocalFile(path)
        | OpenRequest::Directory(path)
        | OpenRequest::Playlist(path) => vec![path.clone()],
        OpenRequest::HttpUrl(url) | OpenRequest::Magnet(url) => vec![PathBuf::from(url)],
        OpenRequest::NovaUri(inner) => expand(inner),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    fn file(name: &str) -> OpenRequest {
        OpenRequest::LocalFile(PathBuf::from(name))
    }

    fn temp_dir() -> PathBuf {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("nova-desktop-core-{}-{id}", std::process::id()));
        fs::create_dir(&path).unwrap();
        path
    }

    #[test]
    fn argv_classifies_every_variant() {
        let args = [
            r"C:\Media\Movie.MKV",
            r"D:\Media\",
            r"C:\Media\list.m3u8",
            "magnet:?xt=urn:btih:abc",
            "https://example.test/a.mp4?token=1",
            r"nova://open?url=C%3A%5CMedia%5CNested.mp4",
        ];
        assert_eq!(
            parse_argv(args).unwrap(),
            vec![
                file(r"C:\Media\Movie.MKV"),
                OpenRequest::Directory(PathBuf::from(r"D:\Media\")),
                OpenRequest::Playlist(PathBuf::from(r"C:\Media\list.m3u8")),
                OpenRequest::Magnet("magnet:?xt=urn:btih:abc".into()),
                OpenRequest::HttpUrl("https://example.test/a.mp4?token=1".into()),
                OpenRequest::NovaUri(Box::new(file(r"C:\Media\Nested.mp4"))),
            ]
        );
    }

    #[test]
    fn existing_directory_is_detected_without_a_trailing_separator() {
        let dir = temp_dir();
        assert_eq!(
            parse_arg(dir.to_str().unwrap()).unwrap(),
            OpenRequest::Directory(dir.clone())
        );
        fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn quoted_arguments_and_command_lines_keep_paths_with_spaces() {
        let line = r#""C:\Media\My Movie.mkv" "D:\List.m3u" magnet:?xt=urn:btih:1"#;
        assert_eq!(
            parse_command_line(line).unwrap(),
            vec![
                file(r"C:\Media\My Movie.mkv"),
                OpenRequest::Playlist(PathBuf::from(r"D:\List.m3u")),
                OpenRequest::Magnet("magnet:?xt=urn:btih:1".into()),
            ]
        );
        assert_eq!(
            parse_argv([r#""C:\Media\My Movie.mkv""#]).unwrap(),
            vec![file(r"C:\Media\My Movie.mkv")]
        );
        assert_eq!(
            parse_command_line(r#""C:\Media\say \"hi\".mkv""#).unwrap(),
            vec![file(r#"C:\Media\say "hi".mkv"#)]
        );
        assert_eq!(
            parse_command_line("  C:\\Media\\a.mp4\tD:\\Media\\  ").unwrap(),
            vec![
                file("C:\\Media\\a.mp4"),
                OpenRequest::Directory(PathBuf::from("D:\\Media\\"))
            ]
        );
    }

    #[test]
    fn percent_encoded_targets_are_decoded_and_allowlisted() {
        assert_eq!(
            parse_arg("nova://open?url=https%3A%2F%2Fexample.test%2Fv.mp4").unwrap(),
            OpenRequest::NovaUri(Box::new(OpenRequest::HttpUrl(
                "https://example.test/v.mp4".into()
            )))
        );
        assert_eq!(
            parse_arg("NOVA://OPEN/?url=magnet%3A%3Fxt%3Durn%3Abtih%3Adeadbeef").unwrap(),
            OpenRequest::NovaUri(Box::new(OpenRequest::Magnet(
                "magnet:?xt=urn:btih:deadbeef".into()
            )))
        );
        assert_eq!(
            parse_arg("nova://open?url=%25%20%25").unwrap(),
            OpenRequest::NovaUri(Box::new(file("% %")))
        );
        for bad in [
            "nova://open?url=file%3A%2F%2F%2FC%3A%2Fsecret.txt",
            "nova://open?url=javascript%3Aalert(1)",
            "nova://open?url=ftp%3A%2F%2Fhost%2Ff",
            "nova://open?url=nova%3A%2F%2Fopen%3Furl%3Dx",
            "nova://evil?url=https%3A%2F%2Fexample.test%2Fx",
            "nova://open/extra?url=https%3A%2F%2Fexample.test%2Fx",
            "nova://open?url=https%3A%2F%2Fexample.test%2Fx&url=https%3A%2F%2Fbad.test%2Fy",
            "nova://open",
        ] {
            assert!(parse_arg(bad).is_err(), "must reject {bad}");
        }
    }

    #[test]
    fn malformed_percent_escapes_are_rejected() {
        for bad in [
            "nova://open?url=%",
            "nova://open?url=%zz",
            "nova://open?url=%2",
            "nova://open?url=%FF",
            "nova://open?url=%00",
        ] {
            assert!(parse_arg(bad).is_err(), "must reject {bad}");
        }
    }

    #[test]
    fn unknown_schemes_control_chars_and_empty_requests_are_rejected() {
        for bad in [
            "ftp://host/a.mp4",
            "file:///C:/a.mp4",
            "javascript:alert(1)",
            "data:text/plain,hello",
            "mailto:someone@example.test",
        ] {
            assert_eq!(
                parse_arg(bad),
                Err(DesktopError::UnsupportedScheme(
                    bad.split(':').next().unwrap().to_owned()
                ))
            );
        }
        // A Windows drive letter is a path, not a scheme.
        assert_eq!(parse_arg("C:relative.mp4").unwrap(), file("C:relative.mp4"));
        assert_eq!(
            parse_arg("a.mp4\u{0000}"),
            Err(DesktopError::ControlCharacter)
        );
        assert_eq!(parse_arg(""), Err(DesktopError::EmptyRequest));
        assert_eq!(
            parse_argv(Vec::<String>::new()),
            Err(DesktopError::EmptyRequest)
        );
        assert_eq!(parse_argv(["ok.mp4", ""]), Err(DesktopError::EmptyRequest));
        assert_eq!(
            parse_command_line("\"unclosed"),
            Err(DesktopError::UnterminatedQuote)
        );
        assert_eq!(
            parse_arg(&"x".repeat(MAX_REQUEST_BYTES + 1)),
            Err(DesktopError::OversizedPayload)
        );
    }

    #[test]
    fn handoff_round_trips_all_variants() {
        let requests = parse_argv([
            r"C:\Media\Movie.mkv",
            r"D:\Media\",
            r"C:\Media\list.m3u",
            "magnet:?xt=urn:btih:abc",
            "https://example.test/v.mp4",
            "nova://open?url=https%3A%2F%2Fexample.test%2Fn.mp4",
        ])
        .unwrap();
        let wire = encode_handoff(&requests).unwrap();
        let declared = u32::from_be_bytes([wire[0], wire[1], wire[2], wire[3]]) as usize;
        assert_eq!(declared, wire.len() - 4);
        assert_eq!(decode_handoff(&wire).unwrap(), requests);
        assert_eq!(
            expand(&requests[5]),
            vec![PathBuf::from("https://example.test/n.mp4")]
        );
        assert_eq!(encode_handoff(&[]), Err(DesktopError::EmptyRequest));
    }

    #[test]
    fn handoff_rejects_oversized_malformed_and_unsafe_payloads() {
        let huge = vec![OpenRequest::LocalFile(PathBuf::from(
            "x".repeat(MAX_HANDOFF_BYTES),
        ))];
        assert_eq!(encode_handoff(&huge), Err(DesktopError::OversizedPayload));
        let over_request = vec![file(&"x".repeat(MAX_REQUEST_BYTES + 1))];
        assert_eq!(
            encode_handoff(&over_request),
            Err(DesktopError::OversizedPayload)
        );
        assert_eq!(
            encode_handoff(&[OpenRequest::Magnet("magnet:?xt=a\nb".into())]),
            Err(DesktopError::ControlCharacter)
        );

        let mut wire = encode_handoff(&[file("a.mp4")]).unwrap();
        wire.truncate(3);
        assert_eq!(decode_handoff(&wire), Err(DesktopError::InvalidEnvelope));

        let mut wire = encode_handoff(&[file("a.mp4")]).unwrap();
        wire.push(0);
        assert_eq!(decode_handoff(&wire), Err(DesktopError::InvalidEnvelope));

        let mut wire = encode_handoff(&[file("a.mp4")]).unwrap();
        wire[0..4].copy_from_slice(&((MAX_HANDOFF_BYTES + 1) as u32).to_be_bytes());
        assert_eq!(decode_handoff(&wire), Err(DesktopError::OversizedPayload));

        let mut wire = encode_handoff(&[file("a.mp4")]).unwrap();
        wire[4] = b'X';
        assert_eq!(
            decode_handoff(&wire),
            Err(DesktopError::UnsupportedEnvelopeVersion)
        );

        let mut wire = encode_handoff(&[file("a.mp4")]).unwrap();
        wire[5] = 0xff;
        assert_eq!(decode_handoff(&wire), Err(DesktopError::InvalidEnvelope));

        let mut wire = encode_handoff(&[file("a.mp4")]).unwrap();
        let bad_line = "NOVA-OPEN/1\nQ\ta.mp4\n".to_owned();
        let len = bad_line.len();
        wire.truncate(4);
        wire.extend_from_slice(&(len as u32).to_be_bytes());
        wire.extend_from_slice(bad_line.as_bytes());
        assert_eq!(decode_handoff(&wire), Err(DesktopError::InvalidEnvelope));
    }
}

//! SMB sources expressed as UNC paths or `smb://` URLs.
//!
//! Windows performs SMB authentication and file access. This module only
//! validates the source and converts URLs to UNC paths; it never opens a
//! connection or retains URL credentials.

use std::fmt;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmbError {
    NotSmb,
    InvalidInput,
    InvalidHost,
    InvalidShare,
    InvalidPath,
    Traversal,
}

impl fmt::Display for SmbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotSmb => "not an SMB source: use \\\\server\\share or smb://server/share",
            Self::InvalidInput => "invalid SMB source",
            Self::InvalidHost => {
                "invalid SMB host: use a DNS/NetBIOS name or an IPv4 address without a port"
            }
            Self::InvalidShare => "invalid SMB source: the share name is missing or invalid",
            Self::InvalidPath => "invalid SMB path component",
            Self::Traversal => "invalid SMB path: parent traversal is not allowed",
        })
    }
}

impl std::error::Error for SmbError {}

/// True for a source with an `smb://` scheme, regardless of whether it validates.
pub fn is_smb_url(path: &Path) -> bool {
    path.to_str().is_some_and(is_smb_url_text)
}

/// True for a conventional UNC prefix. Device namespace paths are not SMB URLs.
pub fn is_unc_path(path: &Path) -> bool {
    path.to_str().is_some_and(has_unc_prefix)
}

/// True when playback or library code should try [`normalize`].
pub fn is_smb_path(path: &Path) -> bool {
    is_smb_url(path) || is_unc_path(path)
}

/// Validate an SMB source and return a conventional Windows UNC path.
///
/// URL userinfo is discarded because Windows file APIs use the current Windows
/// authentication context. Percent escapes are decoded only in URL paths.
pub fn normalize(path: &Path) -> Result<PathBuf, SmbError> {
    let text = path.to_str().ok_or(SmbError::InvalidInput)?;
    if text.chars().any(char::is_control) {
        return Err(SmbError::InvalidInput);
    }
    if is_smb_url_text(text) {
        normalize_url(text)
    } else if has_unc_prefix(text) {
        normalize_unc(text)
    } else {
        Err(SmbError::NotSmb)
    }
}

/// Build a display string without exposing SMB credentials, paths, or query tokens.
pub fn display_source(path: &Path) -> String {
    let Some(text) = path.to_str() else {
        return path.display().to_string();
    };
    if is_smb_url_text(text) {
        return redact_url(text);
    }
    if has_unc_prefix(text) {
        return redact_unc_authority(text);
    }
    path.display().to_string()
}

fn is_smb_url_text(text: &str) -> bool {
    text.split_once("://")
        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("smb"))
}

fn has_unc_prefix(text: &str) -> bool {
    let mut chars = text.chars();
    if !matches!(chars.next(), Some('\\' | '/')) || !matches!(chars.next(), Some('\\' | '/')) {
        return false;
    }
    chars
        .next()
        .is_some_and(|ch| !matches!(ch, '\\' | '/' | '?' | '.'))
}

fn normalize_url(text: &str) -> Result<PathBuf, SmbError> {
    let rest = text.split_once("://").ok_or(SmbError::InvalidInput)?.1;
    if rest.contains(['?', '#']) {
        return Err(SmbError::InvalidInput);
    }
    let authority_end = rest.find(['/', '\\']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let tail = &rest[authority_end..];
    let host = valid_url_authority(authority).ok_or(SmbError::InvalidInput)?;
    build_unc(host, tail, true)
}

fn valid_url_authority(authority: &str) -> Option<&str> {
    let host = match authority.rsplit_once('@') {
        Some((userinfo, host)) => {
            if userinfo.is_empty()
                || userinfo.starts_with(':')
                || userinfo.contains('@')
                || !valid_percent_encoding(userinfo)
            {
                return None;
            }
            host
        }
        None => authority,
    };
    valid_host(host).then_some(host)
}

fn normalize_unc(text: &str) -> Result<PathBuf, SmbError> {
    let rest = &text[2..];
    let host_end = rest.find(['/', '\\']).ok_or(SmbError::InvalidShare)?;
    build_unc(&rest[..host_end], &rest[host_end..], false)
}

fn build_unc(host: &str, tail: &str, decode_url_path: bool) -> Result<PathBuf, SmbError> {
    if !valid_host(host) {
        return Err(SmbError::InvalidHost);
    }
    let decoded;
    let tail = if decode_url_path {
        decoded = percent_decode(tail)?;
        decoded.as_str()
    } else {
        tail
    };
    let mut components = tail.split(['/', '\\']).filter(|part| !part.is_empty());
    let share = components.next().ok_or(SmbError::InvalidShare)?;
    if !valid_path_component(share) {
        return Err(SmbError::InvalidShare);
    }

    let mut unc = String::from(r"\\");
    unc.push_str(host);
    unc.push('\\');
    unc.push_str(share);
    for component in components {
        if component == "." {
            continue;
        }
        if component.trim_end_matches(' ') == ".." {
            return Err(SmbError::Traversal);
        }
        if !valid_path_component(component) {
            return Err(SmbError::InvalidPath);
        }
        unc.push('\\');
        unc.push_str(component);
    }
    Ok(PathBuf::from(unc))
}

fn valid_host(host: &str) -> bool {
    if host.parse::<Ipv4Addr>().is_ok() {
        return true;
    }
    if host.is_empty() || host.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return false;
    }
    if host.contains([':', '[', ']', '@', '/', '\\', '%']) {
        return false;
    }
    let host = host.strip_suffix('.').unwrap_or(host);
    if host.is_empty()
        || host.chars().count() > 253
        || host
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.')
    {
        return false;
    }
    host.split('.').all(|label| {
        !label.is_empty()
            && label.chars().count() <= 63
            && label.chars().next().is_some_and(char::is_alphanumeric)
            && label.chars().next_back().is_some_and(char::is_alphanumeric)
            && label
                .chars()
                .all(|ch| ch.is_alphanumeric() || matches!(ch, '-' | '_'))
    })
}

fn valid_path_component(component: &str) -> bool {
    !component.is_empty()
        && !component.ends_with([' ', '.'])
        && !component
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, ':' | '*' | '?' | '"' | '<' | '>' | '|'))
}

fn valid_percent_encoding(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if bytes
                .get(index + 1..=index + 2)
                .is_none_or(|digits| !digits.iter().all(u8::is_ascii_hexdigit))
            {
                return false;
            }
            index += 3;
        } else {
            index += 1;
        }
    }
    true
}

fn percent_decode(path: &str) -> Result<String, SmbError> {
    let bytes = path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = bytes
                .get(index + 1)
                .and_then(|byte| hex_value(*byte))
                .ok_or(SmbError::InvalidPath)?;
            let low = bytes
                .get(index + 2)
                .and_then(|byte| hex_value(*byte))
                .ok_or(SmbError::InvalidPath)?;
            decoded.push(high * 16 + low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).map_err(|_| SmbError::InvalidPath)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn redact_url(text: &str) -> String {
    let Some((_, rest)) = text.split_once("://") else {
        return "<invalid SMB URL>".to_owned();
    };
    let authority_end = rest.find(['/', '\\', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let Some(host) = valid_url_authority(authority) else {
        return "<invalid SMB URL>".to_owned();
    };
    let suffix = &rest[authority_end..];
    let mut redacted = format!("smb://{host}/…");
    if suffix.contains(['?', '#']) {
        redacted.push_str("?<redacted>");
    }
    redacted
}

fn redact_unc_authority(text: &str) -> String {
    let rest = &text[2..];
    let host_end = rest.find(['/', '\\']).unwrap_or(rest.len());
    let host = rest[..host_end]
        .rsplit('@')
        .next()
        .unwrap_or(&rest[..host_end]);
    if !valid_host(host) {
        return "<invalid SMB source>".to_owned();
    }
    format!(r"\\{host}\…")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn normalized(input: &str) -> PathBuf {
        normalize(Path::new(input)).unwrap_or_else(|error| panic!("{input}: {error}"))
    }

    fn displayed(input: &str) -> String {
        display_source(Path::new(input))
    }

    #[test]
    fn unc_paths_normalize_slashes_and_dot_segments() {
        let expected = PathBuf::from(r"\\Server\Share\Movies\film.mkv");
        for input in [
            r"\\Server\Share\Movies\film.mkv",
            "//Server/Share/Movies/film.mkv",
            r"\/Server/Share\Movies/./film.mkv",
            r"\\Server\\Share\Movies\film.mkv",
        ] {
            assert_eq!(normalized(input), expected, "{input}");
        }
        assert_eq!(
            normalized(r"\\Server\Share"),
            PathBuf::from(r"\\Server\Share")
        );
    }

    #[test]
    fn smb_urls_normalize_to_unc_and_decode_path_escapes() {
        assert_eq!(
            normalized("SMB://Server/Share/My%20Movie.mkv"),
            PathBuf::from(r"\\Server\Share\My Movie.mkv")
        );
        assert_eq!(
            normalized(r"smb://Server\Share\Movies\film.mkv"),
            PathBuf::from(r"\\Server\Share\Movies\film.mkv")
        );
        assert_eq!(
            normalized("smb://server/share/caf%C3%A9.mp4"),
            PathBuf::from(r"\\server\share\café.mp4")
        );
    }

    #[test]
    fn ipv4_and_netbios_style_hosts_are_valid() {
        assert_eq!(
            normalized(r"\\192.168.1.10\Media\film.mkv"),
            PathBuf::from(r"\\192.168.1.10\Media\film.mkv")
        );
        assert!(normalize(Path::new(r"\\MEDIA_SERVER\Share\film.mkv")).is_ok());
        assert!(normalize(Path::new("smb://media-server.example.test/share")).is_ok());
    }

    #[test]
    fn credentials_are_discarded_and_redacted() {
        let path = normalized("smb://alice:top-secret@server/share/Movie.mkv");
        assert_eq!(path, PathBuf::from(r"\\server\share\Movie.mkv"));
        assert!(!path.to_string_lossy().contains("alice"));
        assert_eq!(
            displayed("smb://alice:top-secret@server/share/Movie.mkv?token=secret"),
            "smb://server/…?<redacted>"
        );
        assert_eq!(
            displayed("smb://alice@server/share/Movie.mkv"),
            "smb://server/…"
        );
        assert_eq!(
            displayed("smb://alice:secret@evil@server/share?token=secret"),
            "<invalid SMB URL>"
        );
        assert_eq!(
            displayed("smb://alice:se%zzcret@server/share?token=secret"),
            "<invalid SMB URL>"
        );
        assert_eq!(
            displayed(r"\\alice:secret@server\share\Movie.mkv"),
            r"\\server\…"
        );
        assert_eq!(displayed(r"\\Server\Share\Movies\film.mkv"), r"\\Server\…");
        assert_eq!(displayed("smb://alice:secret@server"), "smb://server/…");
        assert_eq!(displayed("smb://alice:secret"), "<invalid SMB URL>");
        assert!(normalize(Path::new(r"\\alice:secret@server\share\Movie.mkv")).is_err());

        let error = normalize(Path::new("smb://alice:top-secret@bad host/share"))
            .unwrap_err()
            .to_string();
        assert!(!error.contains("alice"));
        assert!(!error.contains("top-secret"));
    }

    #[test]
    fn display_redacts_punctuation_credentials_and_paths() {
        for punctuation in [')', ']', '"', '\'', '`'] {
            let source = format!(
                "smb://alice:{punctuation}password@server/private/Movie.mkv?token={punctuation}secret"
            );
            let shown = displayed(&source);
            assert_eq!(shown, "smb://server/…?<redacted>");
            for secret in ["alice", "password", "private", "Movie.mkv", "secret"] {
                assert!(!shown.contains(secret), "{shown}");
            }
        }
    }

    #[test]
    fn malformed_unc_paths_are_rejected() {
        for input in [
            "",
            r"C:\Media\film.mkv",
            r"\server\share",
            "/server/share",
            r"\\server",
            r"\\server\",
            "///server/share",
            r"\\?\UNC\server\share",
            r"\\.\C:\Media",
            "http://server/share",
        ] {
            assert!(normalize(Path::new(input)).is_err(), "{input}");
        }
    }

    #[test]
    fn invalid_hosts_are_rejected() {
        for host in [
            "bad host",
            "-server",
            "server-",
            ".server",
            "server..lan",
            "999.999.999.999",
            "server:445",
            "[::1]",
            "server%2elan",
        ] {
            assert!(
                normalize(Path::new(&format!(r"\\{host}\share"))).is_err(),
                "{host}"
            );
        }
        for input in [
            "smb://@server/share",
            "smb://:secret@server/share",
            "smb://alice@extra@server/share",
            "smb://alice:se%zzcret@server/share",
            "smb://server",
            "smb://server///",
        ] {
            assert!(normalize(Path::new(input)).is_err(), "{input}");
        }
    }

    #[test]
    fn traversal_and_invalid_path_components_are_rejected() {
        for input in [
            r"\\server\share\..\secret",
            r"\\server\share\folder\..\secret",
            r"\\server\share\.. \secret",
            "smb://server/share/folder/../secret",
            "smb://server/share/%2e%2e/secret",
            r"smb://server/share/%2e%2e%5csecret",
        ] {
            assert_eq!(
                normalize(Path::new(input)).unwrap_err(),
                SmbError::Traversal,
                "{input}"
            );
        }
        for input in [
            r"\\server\share\bad:name.mp4",
            r"\\server\share\bad?.mp4",
            r"\\server\share\trailing.",
            "smb://server/share/bad%00name.mp4",
            "smb://server/share/bad%2",
            "smb://server/share/bad%FFname.mp4",
            "smb://server/share?token=secret",
            "smb://server/share#fragment",
        ] {
            assert!(normalize(Path::new(input)).is_err(), "{input}");
        }
        assert_eq!(
            normalized("smb://server/share/folder/./film.mp4"),
            PathBuf::from(r"\\server\share\folder\film.mp4")
        );
    }

    #[test]
    fn predicates_distinguish_smb_urls_unc_and_local_paths() {
        assert!(is_smb_url(Path::new("SMB://server/share")));
        assert!(!is_smb_url(Path::new(r"\\server\share")));
        assert!(is_unc_path(Path::new(r"\\server\share")));
        assert!(is_unc_path(Path::new("//server/share")));
        assert!(!is_unc_path(Path::new(r"\\?\UNC\server\share")));
        assert!(is_smb_path(Path::new("smb://server/share")));
        assert!(is_smb_path(Path::new(r"\\server\share")));
        assert!(!is_smb_path(Path::new(r"C:\Media\film.mkv")));
        assert!(!is_smb_path(Path::new("https://example.test/film.mp4")));
    }
}

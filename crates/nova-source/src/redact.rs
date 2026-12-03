//! Redaction helpers for logs and error messages.
//!
//! Remote URLs are reduced to `scheme://host`: userinfo, port, path, query,
//! and fragment are dropped. Local paths never appear.

use std::path::Path;

/// Reduce a URL to `scheme://host`.
///
/// Returns `"<redacted-url>"` for anything that cannot be parsed safely. This
/// function never panics and never returns a path, query, fragment, userinfo,
/// or port.
pub fn redact_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return "<redacted-url>".to_owned();
    };
    if scheme.is_empty()
        || !scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return "<redacted-url>".to_owned();
    }

    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host_port = authority.rsplit('@').next().unwrap_or_default();
    let host = if let Some(stripped) = host_port.strip_prefix('[') {
        let Some((inner, _)) = stripped.split_once(']') else {
            return "<redacted-url>".to_owned();
        };
        format!("[{inner}]")
    } else {
        host_port.split(':').next().unwrap_or_default().to_owned()
    };

    if host.is_empty() {
        return "<redacted-url>".to_owned();
    }
    format!("{scheme}://{host}")
}

/// Replace a local path with a fixed marker. The path is never formatted.
pub fn redact_path(_path: &Path) -> &'static str {
    "<local-file>"
}

#[cfg(test)]
mod tests {
    use super::{redact_path, redact_url};
    use std::path::Path;

    #[test]
    fn keeps_scheme_and_host_only() {
        assert_eq!(
            redact_url("https://user:secret@example.com:8443/media/file.mkv?token=abc#part"),
            "https://example.com"
        );
        assert_eq!(
            redact_url("http://127.0.0.1:8080/a?b=c"),
            "http://127.0.0.1"
        );
    }

    #[test]
    fn keeps_ipv6_brackets() {
        assert_eq!(redact_url("http://[::1]:9000/x?y=z"), "http://[::1]");
    }

    #[test]
    fn rejects_malformed_urls_without_leaking() {
        assert_eq!(redact_url("not a url/secret?q=1"), "<redacted-url>");
        assert_eq!(redact_url("https:///path/secret"), "<redacted-url>");
        assert_eq!(redact_url("https://[::1/path"), "<redacted-url>");
        assert_eq!(redact_url("://example.com/secret"), "<redacted-url>");
    }

    #[test]
    fn local_paths_are_not_formatted() {
        let path = Path::new("C:\\Users\\someone\\secret-video.mkv");
        assert_eq!(redact_path(path), "<local-file>");
        assert_eq!(
            redact_path(Path::new("/home/someone/secret.mkv")),
            "<local-file>"
        );
    }
}

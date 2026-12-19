//! Redaction helpers for errors and `Debug` output.
//!
//! A full URL is never emitted: userinfo, path, query, fragment and any
//! credentials are dropped. These helpers are deliberately independent of the
//! parser so they also cover text that came from yt-dlp's stderr.

/// Reduce a URL to `scheme://host[:port]/…`.
///
/// Returns `"<redacted-url>"` for anything that is not a recognizable
/// `scheme://host` URL. Never echoes the input.
pub fn redact_url(raw: &str) -> String {
    if raw
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("magnet:?"))
    {
        return "magnet:<redacted>".to_owned();
    }
    let Some((scheme, rest)) = raw.split_once("://") else {
        return "<redacted-url>".to_owned();
    };
    if !is_valid_scheme(scheme) {
        return "<redacted-url>".to_owned();
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority.rsplit('@').next().unwrap_or_default();
    let host: String = host
        .chars()
        .filter(|ch| !ch.is_control() && !ch.is_whitespace())
        .collect();
    if host.is_empty() {
        return "<redacted-url>".to_owned();
    }
    format!("{scheme}://{host}/…")
}

/// Replace every URL-like token (across any URI scheme such as `http`, `https`,
/// `rtmp`, `rtmps`, `ftp`, `ws`, `wss`, `socks5`, or `magnet:?`) in free text
/// with [`redact_url`].
///
/// yt-dlp error output often includes page/stream URLs and query keys. The
/// surrounding diagnostic text is preserved.
pub fn redact_text(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let mut output = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(relative) = next_url_offset(&lower[cursor..]) {
        let start = cursor + relative;
        output.push_str(&text[cursor..start]);
        let rest = &text[start..];
        let end = rest
            .find(|ch: char| {
                ch.is_whitespace() || matches!(ch, '"' | '\'' | '<' | '>' | '`' | ')' | ']')
            })
            .unwrap_or(rest.len());
        output.push_str(&redact_url(&rest[..end]));
        cursor = start + end;
    }
    output.push_str(&text[cursor..]);
    output
}

fn is_valid_scheme(scheme: &str) -> bool {
    let mut bytes = scheme.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && scheme.len() <= 32
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'))
}

fn next_url_offset(lower_text: &str) -> Option<usize> {
    let magnet = lower_text.find("magnet:?");
    let scheme_url = find_any_scheme_url(lower_text);
    [magnet, scheme_url].into_iter().flatten().min()
}

fn find_any_scheme_url(lower_text: &str) -> Option<usize> {
    let bytes = lower_text.as_bytes();
    let mut search_from = 0;
    while let Some(rel) = lower_text[search_from..].find("://") {
        let colon_pos = search_from + rel;
        let mut start = colon_pos;
        while start > 0 {
            let b = bytes[start - 1];
            if b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.') {
                start -= 1;
            } else {
                break;
            }
        }
        // Trim any leading non-alphabetic scheme chars (e.g. `123http://` or `.https://`).
        while start < colon_pos && !bytes[start].is_ascii_alphabetic() {
            start += 1;
        }
        let scheme = &lower_text[start..colon_pos];
        if is_valid_scheme(scheme) {
            return Some(start);
        }
        search_from = colon_pos + 3;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{redact_text, redact_url};

    #[test]
    fn url_redaction_drops_userinfo_path_query_and_fragment() {
        std::env::set_var("NOVA_MUTE", "1");
        assert_eq!(
            redact_url("https://user:password@media.example.com:8443/private?token=secret#part"),
            "https://media.example.com:8443/…"
        );
        assert_eq!(
            redact_url("http://[::1]:8090/private?token=third"),
            "http://[::1]:8090/…"
        );
        assert_eq!(
            redact_url("rtmps://publisher:streamkey@ingest.example.com/live/secret_stream"),
            "rtmps://ingest.example.com/…"
        );
        assert_eq!(
            redact_url("ftp://ftpuser:ftppass@files.example.com/private/video.mp4"),
            "ftp://files.example.com/…"
        );
        assert_eq!(
            redact_url("magnet:?xt=urn:btih:secret&tr=https://tracker.example/private"),
            "magnet:<redacted>"
        );
    }

    #[test]
    fn malformed_urls_never_echo_the_input() {
        std::env::set_var("NOVA_MUTE", "1");
        assert_eq!(redact_url("not a url?token=secret"), "<redacted-url>");
        assert_eq!(redact_url("https:///path/secret"), "<redacted-url>");
        assert_eq!(redact_url("https://user:pass@/secret"), "<redacted-url>");
    }

    #[test]
    fn text_redaction_covers_http_rtmp_ftp_socks_and_magnet_urls() {
        std::env::set_var("NOVA_MUTE", "1");
        let text = "ERROR https://user:pass@a.example/private?token=first and \
                    HTTP://b.example/other?token=second \
                    rtmp://u:rtmpsecret@live.example/app/key123 \
                    ftp://u:ftpsecret@ftp.example/dir/file.mp4 \
                    socks5://puser:ppass@proxy.example:1080 \
                    magnet:?xt=urn:btih:third";
        let redacted = redact_text(text);
        assert!(!redacted.contains("pass"));
        assert!(!redacted.contains("first"));
        assert!(!redacted.contains("second"));
        assert!(!redacted.contains("third"));
        assert!(!redacted.contains("rtmpsecret"));
        assert!(!redacted.contains("key123"));
        assert!(!redacted.contains("ftpsecret"));
        assert!(!redacted.contains("ppass"));
        assert!(!redacted.contains("/private"));
        assert!(redacted.contains("a.example"));
        assert!(redacted.contains("b.example"));
        assert!(redacted.contains("rtmp://live.example/…"));
        assert!(redacted.contains("ftp://ftp.example/…"));
        assert!(redacted.contains("socks5://proxy.example:1080/…"));
        assert!(redacted.contains("magnet:<redacted>"));
    }
}

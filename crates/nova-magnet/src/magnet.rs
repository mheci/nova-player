//! Magnet parsing and redaction. The raw URI is never formatted for logs.

use crate::error::MagnetError;
use std::fmt;
use std::str::FromStr;

/// A validated magnet link. `Debug` is deliberately redacted.
pub struct MagnetLink {
    raw: String,
}

impl MagnetLink {
    /// The raw URI, for passing to rqbit only.
    pub fn as_str(&self) -> &str {
        &self.raw
    }
}

impl FromStr for MagnetLink {
    type Err = MagnetError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let query = raw
            .strip_prefix("magnet:?")
            .ok_or(MagnetError::InvalidMagnet("missing magnet:? prefix"))?;
        let has_topic = query.split('&').any(|part| {
            part.strip_prefix("xt=urn:btih:")
                .is_some_and(|hash| match hash.len() {
                    32 => hash.bytes().all(|byte| byte.is_ascii_alphanumeric()),
                    40 => hash.bytes().all(|byte| byte.is_ascii_hexdigit()),
                    _ => false,
                })
        });
        if !has_topic {
            return Err(MagnetError::InvalidMagnet("missing btih topic"));
        }
        Ok(Self {
            raw: raw.to_owned(),
        })
    }
}

impl fmt::Debug for MagnetLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<magnet>")
    }
}

impl Clone for MagnetLink {
    fn clone(&self) -> Self {
        Self {
            raw: self.raw.clone(),
        }
    }
}

/// Fixed label for magnets in logs.
pub fn redact_magnet(_magnet: &str) -> &'static str {
    "<magnet>"
}

/// Reduce a tracker URL to its scheme and host.
pub fn redact_tracker(url: &str) -> String {
    nova_source::redact::redact_url(url)
}

#[cfg(test)]
mod tests {
    use super::{redact_magnet, redact_tracker, MagnetLink};
    use crate::MagnetError;

    #[test]
    fn rejects_links_without_a_btih_topic() {
        assert!(matches!(
            "magnet:?dn=secret".parse::<MagnetLink>(),
            Err(MagnetError::InvalidMagnet(_))
        ));
        assert!(matches!(
            "http://tracker.example/secret".parse::<MagnetLink>(),
            Err(MagnetError::InvalidMagnet(_))
        ));
        assert!(matches!(
            "magnet:?xt=urn:btih:not-a-hash".parse::<MagnetLink>(),
            Err(MagnetError::InvalidMagnet(_))
        ));
    }

    #[test]
    fn accepts_hex_and_base32_topics() {
        assert!("magnet:?xt=urn:btih:ABCDEFGHIJKLMNOPQRSTUVWXYZ234567"
            .parse::<MagnetLink>()
            .is_ok());
        assert!(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567"
                .parse::<MagnetLink>()
                .is_ok()
        );
    }

    #[test]
    fn debug_and_redactors_do_not_leak_the_uri() {
        let magnet: MagnetLink = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Secret+Video&tr=udp://tracker.example:1337/announce?key=abc"
            .parse()
            .expect("valid magnet");
        let debug = format!("{magnet:?}");
        assert_eq!(debug, "<magnet>");
        assert!(!debug.contains("tracker.example"));
        assert_eq!(redact_magnet(magnet.as_str()), "<magnet>");
        assert_eq!(
            redact_tracker("https://user:pass@tracker.example:8080/announce?token=abc"),
            "https://tracker.example"
        );
    }
}

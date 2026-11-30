//! UI-free network authentication model: challenges, prompts, cached credentials and retries.
//!
//! This module performs no I/O. A caller supplies the response classification,
//! receives the next action, and performs the network request itself. No secret
//! is ever kept in flow state or in an error; only the caller-owned action and
//! the credential store carry it.

use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::credentials::{self, CredentialError};
use crate::net_webdav;

const MAX_HOST_CHARS: usize = 253;
const MAX_REALM_CHARS: usize = 128;
const MAX_HEADER_CHARS: usize = 4096;
const MAX_USERNAME_BYTES: usize = 256;
const MAX_KEY_CHARS: usize = 256;
const KEY_PREFIX: &str = "network-auth/v1/";

/// Transport that requested authentication. WebDAV schemes are kept distinct
/// from plain HTTP so cached credentials cannot cross that boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AuthScheme {
    Http,
    Https,
    Webdav,
    Webdavs,
    Ftp,
    Ftps,
    Sftp,
    Rtsp,
    Rtsps,
    Smb,
}

impl AuthScheme {
    pub fn from_scheme(text: &str) -> Option<Self> {
        if text.eq_ignore_ascii_case("http") {
            Some(Self::Http)
        } else if text.eq_ignore_ascii_case("https") {
            Some(Self::Https)
        } else if text.eq_ignore_ascii_case("webdav") {
            Some(Self::Webdav)
        } else if text.eq_ignore_ascii_case("webdavs") {
            Some(Self::Webdavs)
        } else if text.eq_ignore_ascii_case("ftp") {
            Some(Self::Ftp)
        } else if text.eq_ignore_ascii_case("ftps") {
            Some(Self::Ftps)
        } else if text.eq_ignore_ascii_case("sftp") {
            Some(Self::Sftp)
        } else if text.eq_ignore_ascii_case("rtsp") {
            Some(Self::Rtsp)
        } else if text.eq_ignore_ascii_case("rtsps") {
            Some(Self::Rtsps)
        } else if text.eq_ignore_ascii_case("smb") {
            Some(Self::Smb)
        } else {
            None
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
            Self::Webdav => "webdav",
            Self::Webdavs => "webdavs",
            Self::Ftp => "ftp",
            Self::Ftps => "ftps",
            Self::Sftp => "sftp",
            Self::Rtsp => "rtsp",
            Self::Rtsps => "rtsps",
            Self::Smb => "smb",
        }
    }

    pub fn is_http(self) -> bool {
        matches!(
            self,
            Self::Http | Self::Https | Self::Webdav | Self::Webdavs
        )
    }

    pub fn is_rtsp(self) -> bool {
        matches!(self, Self::Rtsp | Self::Rtsps)
    }
}

impl From<net_webdav::NetScheme> for AuthScheme {
    fn from(scheme: net_webdav::NetScheme) -> Self {
        match scheme {
            net_webdav::NetScheme::Ftp => Self::Ftp,
            net_webdav::NetScheme::Ftps => Self::Ftps,
            net_webdav::NetScheme::Sftp => Self::Sftp,
            net_webdav::NetScheme::Webdav => Self::Webdav,
            net_webdav::NetScheme::Webdavs => Self::Webdavs,
        }
    }
}

/// How the caller should authenticate once a challenge is classified.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AuthMethod {
    Basic,
    Digest,
    Password,
    /// Windows owns SMB auth; there is no in-app password prompt.
    WindowsDelegated,
}

impl AuthMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Basic => "basic",
            Self::Digest => "digest",
            Self::Password => "password",
            Self::WindowsDelegated => "windows",
        }
    }
}

/// An auth challenge with a validated host and a sanitized realm hint.
#[derive(Clone, PartialEq, Eq)]
pub struct AuthChallenge {
    scheme: AuthScheme,
    host: String,
    method: AuthMethod,
    realm_hint: Option<String>,
}

impl AuthChallenge {
    /// Classify a challenge from a scheme, host and `WWW-Authenticate` value.
    /// FTP/SFTP always use a password; SMB is delegated to Windows.
    pub fn new(scheme: AuthScheme, host: &str, header: Option<&str>) -> Result<Self, AuthError> {
        let host = normalize_host(host)?;
        let (method, realm_hint) = if scheme == AuthScheme::Smb {
            (AuthMethod::WindowsDelegated, None)
        } else if scheme.is_http() || scheme.is_rtsp() {
            header
                .and_then(parse_auth_header)
                .unwrap_or((AuthMethod::Basic, None))
        } else {
            (AuthMethod::Password, None)
        };
        Ok(Self {
            scheme,
            host,
            method,
            realm_hint,
        })
    }

    /// Extract the scheme and host from a URL without retaining userinfo, path
    /// or query text. The URL is never used for network access here.
    pub fn from_url(url: &str, header: Option<&str>) -> Result<Self, AuthError> {
        let url = url.trim();
        let (scheme, rest) = url.split_once("://").ok_or(AuthError::InvalidScheme)?;
        let scheme = AuthScheme::from_scheme(scheme).ok_or(AuthError::InvalidScheme)?;
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        if authority.matches('@').count() > 1 {
            return Err(AuthError::InvalidHost);
        }
        let host = authority.rsplit('@').next().unwrap_or_default();
        Self::new(scheme, host, header)
    }

    pub fn scheme(&self) -> AuthScheme {
        self.scheme
    }

    pub fn method(&self) -> AuthMethod {
        self.method
    }

    pub fn realm_hint(&self) -> Option<&str> {
        self.realm_hint.as_deref()
    }

    /// Scheme, validated host and a path ellipsis; never userinfo or queries.
    pub fn display_host(&self) -> String {
        format!("{}://{}/…", self.scheme.as_str(), self.host)
    }

    pub fn credential_key(&self) -> Result<CredentialKey, AuthError> {
        CredentialKey::new(self.scheme, &self.host, self.realm_hint.as_deref())
    }
}

impl fmt::Display for AuthChallenge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {} auth for {}",
            self.scheme.as_str(),
            self.method.as_str(),
            self.display_host()
        )?;
        if let Some(realm) = &self.realm_hint {
            write!(f, " (realm: {realm})")?;
        }
        Ok(())
    }
}

impl fmt::Debug for AuthChallenge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthChallenge")
            .field("scheme", &self.scheme)
            .field("method", &self.method)
            .field("display_host", &self.display_host())
            .field("realm_hint", &self.realm_hint)
            .finish()
    }
}

/// What the UI may show while a credential is pending. Contains no secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingPrompt {
    pub scheme: AuthScheme,
    pub method: AuthMethod,
    pub display_host: String,
    pub realm_hint: Option<String>,
    pub attempts_remaining: u8,
    pub remember_device: bool,
}

impl fmt::Display for PendingPrompt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {} auth for {} ({} attempts remaining)",
            self.scheme.as_str(),
            self.method.as_str(),
            self.display_host,
            self.attempts_remaining
        )
    }
}

/// A caller-supplied username and secret. Debug and Display never print either.
#[derive(Clone, PartialEq, Eq)]
pub struct Credential {
    username: String,
    secret: String,
}

impl Credential {
    pub fn new(username: impl Into<String>, secret: impl Into<String>) -> Result<Self, AuthError> {
        let username = username.into();
        let secret = secret.into();
        if username.is_empty()
            || username.len() > MAX_USERNAME_BYTES
            || username.chars().any(|ch| ch.is_control())
            || secret.len() > credentials::MAX_SECRET_BYTES
        {
            return Err(AuthError::InvalidCredential);
        }
        Ok(Self { username, secret })
    }

    pub fn username(&self) -> &str {
        &self.username
    }

    pub fn secret(&self) -> &str {
        &self.secret
    }
}

impl fmt::Display for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Credential(<redacted>)")
    }
}

impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credential")
            .field("username", &"<redacted>")
            .field("secret", &"<redacted>")
            .finish()
    }
}

/// Store target derived from scheme, host and realm. The realm is hashed so it
/// cannot leak through the target name; the hash is not a security boundary.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct CredentialKey(String);

impl CredentialKey {
    pub fn new(scheme: AuthScheme, host: &str, realm: Option<&str>) -> Result<Self, AuthError> {
        let host = normalize_host(host)?;
        let mut encoded = String::new();
        for byte in host.bytes() {
            if byte.is_ascii_alphanumeric()
                || matches!(byte, b'-' | b'_' | b'.' | b':' | b'[' | b']')
            {
                encoded.push(char::from(byte));
            } else {
                encoded.push_str(&format!("%{byte:02X}"));
            }
        }
        let digest = realm_digest(realm.unwrap_or_default());
        let key = format!("{KEY_PREFIX}{}/{encoded}/{digest:016x}", scheme.as_str());
        if key.len() > MAX_KEY_CHARS || key.contains('\0') {
            return Err(AuthError::InvalidKey);
        }
        Ok(Self(key))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CredentialKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for CredentialKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("CredentialKey").field(&self.0).finish()
    }
}

/// Backing store abstraction. Implementations must not log the credential.
pub trait CredentialStore {
    fn set(&self, key: &CredentialKey, credential: &Credential) -> Result<(), AuthError>;
    fn get(&self, key: &CredentialKey) -> Result<Option<Credential>, AuthError>;
    fn delete(&self, key: &CredentialKey) -> Result<(), AuthError>;
}

#[derive(Serialize, Deserialize)]
struct StoredCredential {
    username: String,
    secret: String,
}

/// Adapter over the per-user Windows Credential Manager store.
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsCredentialStore;

impl CredentialStore for WindowsCredentialStore {
    fn set(&self, key: &CredentialKey, credential: &Credential) -> Result<(), AuthError> {
        let stored = StoredCredential {
            username: credential.username().to_owned(),
            secret: credential.secret().to_owned(),
        };
        let json = serde_json::to_string(&stored).map_err(|_| AuthError::InvalidCredential)?;
        credentials::CredentialStore.set(key.as_str(), &json)?;
        Ok(())
    }

    fn get(&self, key: &CredentialKey) -> Result<Option<Credential>, AuthError> {
        let Some(json) = credentials::CredentialStore.get(key.as_str())? else {
            return Ok(None);
        };
        let stored: StoredCredential =
            serde_json::from_str(&json).map_err(|_| AuthError::InvalidStoredCredential)?;
        Credential::new(stored.username, stored.secret).map(Some)
    }

    fn delete(&self, key: &CredentialKey) -> Result<(), AuthError> {
        credentials::CredentialStore.delete(key.as_str())?;
        Ok(())
    }
}

/// Result classification supplied by the caller after a network attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthFailure {
    Unauthorized,
    Forbidden,
    Timeout,
    Network,
    /// TLS/certificate failures are terminal: never retry or reprompt on these.
    TlsCertificate,
    Exhausted,
    Cancelled,
}

impl fmt::Display for AuthFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unauthorized => "authentication was rejected",
            Self::Forbidden => "access was denied",
            Self::Timeout => "the network attempt timed out",
            Self::Network => "the network attempt failed",
            Self::TlsCertificate => "the TLS certificate was not accepted",
            Self::Exhausted => "authentication attempts were exhausted",
            Self::Cancelled => "authentication was cancelled",
        })
    }
}

impl AuthFailure {
    pub fn from_status(status: u16) -> Self {
        match status {
            401 => Self::Unauthorized,
            403 => Self::Forbidden,
            _ => Self::Network,
        }
    }

    /// Classify a short diagnostic without retaining or echoing its text.
    pub fn from_detail(detail: &str) -> Self {
        let lower = detail.to_ascii_lowercase();
        if lower.contains("tls")
            || lower.contains("ssl")
            || lower.contains("certificate")
            || lower.contains("handshake")
        {
            Self::TlsCertificate
        } else if lower.contains("401") || lower.contains("unauthorized") {
            Self::Unauthorized
        } else if lower.contains("403") || lower.contains("forbidden") {
            Self::Forbidden
        } else if lower.contains("timed out") || lower.contains("timeout") {
            Self::Timeout
        } else if lower.contains("cancel") {
            Self::Cancelled
        } else {
            Self::Network
        }
    }

    /// A rejected credential must be evicted from the cache.
    pub fn is_explicit_rejection(self) -> bool {
        matches!(self, Self::Unauthorized | Self::Forbidden)
    }

    pub fn is_retryable(self) -> bool {
        matches!(self, Self::Unauthorized | Self::Timeout | Self::Network)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    pub max_attempts: u8,
    pub base_backoff: Duration,
    pub max_backoff: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            base_backoff: Duration::from_millis(250),
            max_backoff: Duration::from_secs(2),
        }
    }
}

impl RetryPolicy {
    pub fn new(max_attempts: u8, base_backoff: Duration, max_backoff: Duration) -> Self {
        Self {
            max_attempts: max_attempts.max(1),
            base_backoff,
            max_backoff,
        }
    }

    /// Exponential backoff for the Nth failed attempt, capped at `max_backoff`.
    pub fn backoff(&self, failed_attempt: u8) -> Duration {
        let mut delay = self.base_backoff.min(self.max_backoff);
        for _ in 1..failed_attempt {
            delay = delay.checked_mul(2).unwrap_or(self.max_backoff);
            if delay >= self.max_backoff {
                return self.max_backoff;
            }
        }
        delay
    }

    pub fn allows(self, failure: AuthFailure) -> bool {
        failure.is_retryable()
    }
}

/// Work the caller must perform outside this module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthAction {
    Prompt(PendingPrompt),
    /// Use this credential for the next attempt; do not store it in UI state.
    UseCredential(Credential),
    /// Wait `delay`, then use the credential if one was cached.
    RetryAfter {
        delay: Duration,
        credential: Option<Credential>,
    },
    /// Windows owns SMB auth; no credential is needed.
    Delegated {
        display_host: String,
    },
    Done,
    Cancelled,
    Failed(AuthFailure),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthState {
    Idle,
    Prompting,
    Attempting,
    Succeeded,
    Delegated,
    Cancelled,
    Failed(AuthFailure),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    InvalidScheme,
    InvalidHost,
    InvalidChallenge,
    InvalidKey,
    InvalidCredential,
    InvalidStoredCredential,
    Store(CredentialError),
    Busy,
    NoPendingPrompt,
    NoActiveAttempt,
}

impl fmt::Display for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidScheme => "unsupported network authentication scheme",
            Self::InvalidHost => "invalid authentication host",
            Self::InvalidChallenge => "invalid authentication challenge",
            Self::InvalidKey => "invalid credential key",
            Self::InvalidCredential => "invalid username or secret",
            Self::InvalidStoredCredential => "stored credential is malformed",
            Self::Store(error) => return write!(f, "credential store: {error}"),
            Self::Busy => "an authentication attempt is already in progress",
            Self::NoPendingPrompt => "there is no pending credential prompt",
            Self::NoActiveAttempt => "there is no active authentication attempt",
        })
    }
}

impl std::error::Error for AuthError {}

impl From<CredentialError> for AuthError {
    fn from(error: CredentialError) -> Self {
        Self::Store(error)
    }
}

/// Headless auth flow: no sockets, no UI, no secrets retained after submit.
pub struct AuthFlow<S> {
    store: S,
    policy: RetryPolicy,
    state: AuthState,
    challenge: Option<AuthChallenge>,
    pending: Option<PendingPrompt>,
    key: Option<CredentialKey>,
    remember_device: bool,
    attempts_remaining: u8,
}

impl<S> fmt::Debug for AuthFlow<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthFlow")
            .field("state", &self.state)
            .field("attempts_remaining", &self.attempts_remaining)
            .field("key", &self.key)
            .finish()
    }
}

impl<S: CredentialStore> AuthFlow<S> {
    pub fn new(store: S, policy: RetryPolicy) -> Self {
        Self {
            store,
            policy,
            state: AuthState::Idle,
            challenge: None,
            pending: None,
            key: None,
            remember_device: false,
            attempts_remaining: policy.max_attempts,
        }
    }

    pub fn state(&self) -> AuthState {
        self.state
    }

    pub fn pending(&self) -> Option<&PendingPrompt> {
        self.pending.as_ref()
    }

    pub fn attempts_remaining(&self) -> u8 {
        self.attempts_remaining
    }

    /// Start a flow: use a cached credential if present, otherwise prompt.
    pub fn begin(&mut self, challenge: &AuthChallenge) -> Result<AuthAction, AuthError> {
        if matches!(self.state, AuthState::Prompting | AuthState::Attempting) {
            return Err(AuthError::Busy);
        }
        self.challenge = Some(challenge.clone());
        self.pending = None;
        self.remember_device = false;
        self.attempts_remaining = self.policy.max_attempts;

        if challenge.method() == AuthMethod::WindowsDelegated {
            self.key = None;
            self.state = AuthState::Delegated;
            return Ok(AuthAction::Delegated {
                display_host: challenge.display_host(),
            });
        }

        let key = challenge.credential_key()?;
        self.key = Some(key.clone());
        self.state = AuthState::Attempting;
        if let Some(credential) = self.store.get(&key)? {
            return Ok(AuthAction::UseCredential(credential));
        }
        Ok(self.show_prompt())
    }

    /// Opt in or out of remembering this credential on the device.
    pub fn set_remember_device(&mut self, remember: bool) -> Result<(), AuthError> {
        let pending = self.pending.as_mut().ok_or(AuthError::NoPendingPrompt)?;
        pending.remember_device = remember;
        self.remember_device = remember;
        Ok(())
    }

    /// Consume the entered secret: it is only persisted when requested, and is
    /// handed back to the caller for one attempt. Flow state keeps no secret.
    pub fn submit(&mut self, credential: Credential) -> Result<AuthAction, AuthError> {
        let key = self.key.clone().ok_or(AuthError::NoPendingPrompt)?;
        let pending = self.pending.take().ok_or(AuthError::NoPendingPrompt)?;
        if pending.remember_device {
            self.store.set(&key, &credential)?;
        }
        self.state = AuthState::Attempting;
        Ok(AuthAction::UseCredential(credential))
    }

    /// Classify the caller's attempt result and pick the next action.
    pub fn resolve(&mut self, result: Result<(), AuthFailure>) -> Result<AuthAction, AuthError> {
        if !matches!(self.state, AuthState::Attempting | AuthState::Delegated) {
            return Err(AuthError::NoActiveAttempt);
        }
        let Ok(()) = result else {
            return self.on_failure(result.unwrap_err());
        };
        self.pending = None;
        self.state = AuthState::Succeeded;
        Ok(AuthAction::Done)
    }

    fn on_failure(&mut self, failure: AuthFailure) -> Result<AuthAction, AuthError> {
        if !matches!(self.state, AuthState::Attempting | AuthState::Delegated) {
            return Err(AuthError::NoActiveAttempt);
        }
        if failure == AuthFailure::Cancelled {
            self.pending = None;
            self.state = AuthState::Cancelled;
            return Ok(AuthAction::Cancelled);
        }

        self.attempts_remaining = self.attempts_remaining.saturating_sub(1);
        if failure.is_explicit_rejection() {
            if let Some(key) = &self.key {
                match self.store.delete(key) {
                    Ok(()) | Err(AuthError::Store(CredentialError::NotFound)) => {}
                    Err(error) => return Err(error),
                }
            }
        }

        let retryable = self.policy.allows(failure) && self.attempts_remaining > 0;
        if !retryable {
            self.pending = None;
            let final_failure = if self.policy.allows(failure) && self.attempts_remaining == 0 {
                AuthFailure::Exhausted
            } else {
                failure
            };
            self.state = AuthState::Failed(final_failure);
            return Ok(AuthAction::Failed(final_failure));
        }

        if failure == AuthFailure::Unauthorized {
            // The rejected credential was evicted; ask for a fresh one.
            return Ok(self.show_prompt());
        }

        // A timeout or transient network error keeps a remembered credential;
        // without one there is nothing safe to retry with, so prompt again.
        let credential = self
            .key
            .as_ref()
            .map(|key| self.store.get(key))
            .transpose()?
            .flatten();
        if credential.is_none() {
            return Ok(self.show_prompt());
        }
        let failed_attempt = self.policy.max_attempts - self.attempts_remaining;
        Ok(AuthAction::RetryAfter {
            delay: self.policy.backoff(failed_attempt),
            credential,
        })
    }

    fn show_prompt(&mut self) -> AuthAction {
        let challenge = self.challenge.as_ref().expect("begin stores the challenge");
        let prompt = PendingPrompt {
            scheme: challenge.scheme(),
            method: challenge.method(),
            display_host: challenge.display_host(),
            realm_hint: challenge.realm_hint().map(str::to_owned),
            attempts_remaining: self.attempts_remaining,
            remember_device: self.remember_device,
        };
        self.pending = Some(prompt.clone());
        self.state = AuthState::Prompting;
        AuthAction::Prompt(prompt)
    }

    /// Cancel a prompt or in-flight attempt. Terminal states are unchanged.
    pub fn cancel(&mut self) -> bool {
        if matches!(
            self.state,
            AuthState::Idle | AuthState::Succeeded | AuthState::Cancelled | AuthState::Failed(_)
        ) {
            return false;
        }
        self.pending = None;
        self.state = AuthState::Cancelled;
        true
    }
}

fn parse_auth_header(header: &str) -> Option<(AuthMethod, Option<String>)> {
    let bounded: String = header.chars().take(MAX_HEADER_CHARS).collect();
    let lower = bounded.to_ascii_lowercase();
    let basic = lower.find("basic");
    let digest = lower.find("digest");
    let method = match (basic, digest) {
        (Some(basic), Some(digest)) if digest < basic => AuthMethod::Digest,
        (Some(_), _) => AuthMethod::Basic,
        (None, Some(_)) => AuthMethod::Digest,
        (None, None) => return None,
    };
    Some((method, realm_hint(&bounded)))
}

fn realm_hint(header: &str) -> Option<String> {
    let lower = header.to_ascii_lowercase();
    let start = lower.find("realm=")? + "realm=".len();
    let rest = header.get(start..)?.trim_start();
    let raw = if let Some(quoted) = rest.strip_prefix('"') {
        quoted.split('"').next().unwrap_or_default()
    } else {
        rest.split([',', ' ']).next().unwrap_or_default()
    };
    let mut hint = String::new();
    for ch in raw.trim().chars().take(MAX_REALM_CHARS) {
        if !ch.is_control() {
            hint.push(ch);
        }
    }
    let hint = hint.trim().to_owned();
    (!hint.is_empty()).then_some(hint)
}

fn normalize_host(host: &str) -> Result<String, AuthError> {
    let host = host.trim().trim_end_matches('.');
    if host.is_empty()
        || host.len() > MAX_HOST_CHARS
        || host.chars().any(|ch| {
            ch.is_control() || ch.is_whitespace() || matches!(ch, '@' | '/' | '\\' | '?' | '#')
        })
    {
        return Err(AuthError::InvalidHost);
    }
    if let Some(inner) = host
        .strip_prefix('[')
        .and_then(|text| text.strip_suffix(']'))
    {
        return inner
            .parse::<Ipv6Addr>()
            .map(|_| host.to_ascii_lowercase())
            .map_err(|_| AuthError::InvalidHost);
    }
    if host.contains(['[', ']', ':']) {
        return Err(AuthError::InvalidHost);
    }
    if host.parse::<Ipv4Addr>().is_ok() {
        return Ok(host.to_owned());
    }
    let valid = host.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    });
    if valid {
        Ok(host.to_ascii_lowercase())
    } else {
        Err(AuthError::InvalidHost)
    }
}

/// Deterministic FNV-1a digest, used only to keep realm text out of key names.
fn realm_digest(text: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net_rtsp;
    use std::cell::RefCell;
    use std::collections::HashMap;

    const SECRET: &str = "s3cr3t-top-secret";

    #[derive(Default)]
    struct FakeStore {
        values: RefCell<HashMap<String, Credential>>,
        deleted: RefCell<Vec<String>>,
    }

    impl CredentialStore for FakeStore {
        fn set(&self, key: &CredentialKey, credential: &Credential) -> Result<(), AuthError> {
            self.values
                .borrow_mut()
                .insert(key.as_str().to_owned(), credential.clone());
            Ok(())
        }

        fn get(&self, key: &CredentialKey) -> Result<Option<Credential>, AuthError> {
            Ok(self.values.borrow().get(key.as_str()).cloned())
        }

        fn delete(&self, key: &CredentialKey) -> Result<(), AuthError> {
            self.deleted.borrow_mut().push(key.as_str().to_owned());
            self.values.borrow_mut().remove(key.as_str());
            Ok(())
        }
    }

    fn challenge(url: &str, header: Option<&str>) -> AuthChallenge {
        AuthChallenge::from_url(url, header).expect("valid challenge")
    }

    fn credential() -> Credential {
        Credential::new("alice", SECRET).expect("valid credential")
    }

    #[test]
    fn classifications_cover_http_digest_ftp_sftp_rtsp_and_smb() {
        for (url, scheme, method) in [
            ("http://host/a", AuthScheme::Http, AuthMethod::Basic),
            ("WEBDAV://host/a", AuthScheme::Webdav, AuthMethod::Basic),
            ("webdavs://host/a", AuthScheme::Webdavs, AuthMethod::Basic),
            ("ftp://host/a", AuthScheme::Ftp, AuthMethod::Password),
            ("ftps://host/a", AuthScheme::Ftps, AuthMethod::Password),
            ("sftp://host/a", AuthScheme::Sftp, AuthMethod::Password),
            ("rtsp://host/live", AuthScheme::Rtsp, AuthMethod::Basic),
            ("rtsps://host/live", AuthScheme::Rtsps, AuthMethod::Basic),
            (
                "smb://host/share",
                AuthScheme::Smb,
                AuthMethod::WindowsDelegated,
            ),
        ] {
            let parsed = challenge(url, None);
            assert_eq!(parsed.scheme(), scheme, "{url}");
            assert_eq!(parsed.method(), method, "{url}");
        }

        let digest = challenge(
            "https://alice:pw@dav.example.test/share/a.mp4?token=secret",
            Some("Digest realm=\"Cameras\", qop=\"auth\""),
        );
        assert_eq!(digest.method(), AuthMethod::Digest);
        assert_eq!(digest.realm_hint(), Some("Cameras"));
        assert_eq!(digest.display_host(), "https://dav.example.test/…");
        assert!(AuthScheme::from_scheme("RTSPS").is_some());
        assert!(AuthScheme::from_scheme("file").is_none());
        assert_eq!(
            AuthScheme::from(net_webdav::NetScheme::Webdavs),
            AuthScheme::Webdavs
        );
        assert_eq!(
            AuthScheme::from_scheme(net_rtsp::Protocol::Rtsp.scheme()),
            Some(AuthScheme::Rtsp)
        );
    }

    #[test]
    fn malformed_hosts_and_headers_never_echo_secrets() {
        for url in [
            "https://user:s3cr3t@bad host/a",
            "ftp://user:s3cr3t@host@evil/a",
            "rtsp://user:s3cr3t@[gg::1]/a",
            "smb://user:s3cr3t@host:445/share",
        ] {
            let error = AuthChallenge::from_url(url, None)
                .expect_err(url)
                .to_string();
            assert!(!error.contains("s3cr3t"), "{error}");
            assert!(!error.contains("user"), "{error}");
        }
        let parsed = challenge(
            "webdavs://host/a",
            Some("Basic realm=\"a<b>c\\d\"\r\nsecret=s3cr3t"),
        );
        assert_eq!(parsed.method(), AuthMethod::Basic);
        assert!(!format!("{parsed:?}").contains("s3cr3t"));
        assert_eq!(
            AuthFailure::from_detail("SSL certificate verify failed: s3cr3t"),
            AuthFailure::TlsCertificate
        );
        assert_eq!(AuthFailure::from_status(401), AuthFailure::Unauthorized);
        assert_eq!(AuthFailure::from_status(403), AuthFailure::Forbidden);
        assert_eq!(AuthFailure::from_status(500), AuthFailure::Network);
    }

    #[test]
    fn prompt_then_submit_then_success_keeps_no_secret_in_state() {
        let mut flow = AuthFlow::new(FakeStore::default(), RetryPolicy::default());
        let parsed = challenge("webdavs://dav.example.test/share/a.mp4", None);
        let prompt = match flow.begin(&parsed).unwrap() {
            AuthAction::Prompt(prompt) => prompt,
            other => panic!("expected prompt, got {other:?}"),
        };
        assert_eq!(prompt.scheme, AuthScheme::Webdavs);
        assert_eq!(prompt.method, AuthMethod::Basic);
        assert_eq!(prompt.display_host, "webdavs://dav.example.test/…");
        assert_eq!(prompt.attempts_remaining, 3);
        assert!(!prompt.remember_device);
        assert_eq!(flow.state(), AuthState::Prompting);

        match flow.submit(credential()).unwrap() {
            AuthAction::UseCredential(used) => assert_eq!(used.secret(), SECRET),
            other => panic!("expected credential use, got {other:?}"),
        }
        assert!(flow.pending().is_none());
        assert_eq!(flow.state(), AuthState::Attempting);
        for shown in [format!("{flow:?}"), format!("{:?}", flow.state())] {
            assert!(!shown.contains(SECRET), "{shown}");
        }

        assert_eq!(flow.resolve(Ok(())).unwrap(), AuthAction::Done);
        assert_eq!(flow.state(), AuthState::Succeeded);
    }

    #[test]
    fn remember_device_caches_and_reuses_the_credential_with_backoff() {
        let store = FakeStore::default();
        let policy = RetryPolicy::new(2, Duration::from_millis(10), Duration::from_millis(40));
        let mut flow = AuthFlow::new(store, policy);
        let parsed = challenge("sftp://host/a.mp4", None);
        assert!(matches!(
            flow.begin(&parsed).unwrap(),
            AuthAction::Prompt(_)
        ));
        flow.set_remember_device(true).unwrap();
        assert!(flow.pending().unwrap().remember_device);
        flow.submit(credential()).unwrap();

        let action = flow.resolve(Err(AuthFailure::Timeout)).unwrap();
        let AuthAction::RetryAfter { delay, credential } = action else {
            panic!("expected retry, got {action:?}");
        };
        assert_eq!(delay, Duration::from_millis(10));
        assert_eq!(credential.unwrap().secret(), SECRET);
        assert_eq!(flow.attempts_remaining(), 1);

        flow.resolve(Err(AuthFailure::Network)).unwrap();
        assert_eq!(flow.state(), AuthState::Failed(AuthFailure::Exhausted));
    }

    #[test]
    fn unauthorized_reprompts_after_eviction_and_exhausts_bounded_attempts() {
        let store = FakeStore::default();
        let mut flow = AuthFlow::new(store, RetryPolicy::new(2, Duration::ZERO, Duration::ZERO));
        let parsed = challenge("rtsp://cam.test/live", None);
        assert!(matches!(
            flow.begin(&parsed).unwrap(),
            AuthAction::Prompt(_)
        ));
        flow.set_remember_device(true).unwrap();
        flow.submit(credential()).unwrap();

        let action = flow.resolve(Err(AuthFailure::Unauthorized)).unwrap();
        let AuthAction::Prompt(prompt) = action else {
            panic!("expected fresh prompt, got {action:?}");
        };
        assert_eq!(prompt.attempts_remaining, 1);
        assert!(prompt.remember_device);
        assert_eq!(flow.state(), AuthState::Prompting);
        assert!(store_value(&flow).is_none());
        assert!(matches!(
            flow.submit(credential()).unwrap(),
            AuthAction::UseCredential(_)
        ));

        let action = flow.resolve(Err(AuthFailure::Unauthorized)).unwrap();
        assert_eq!(action, AuthAction::Failed(AuthFailure::Exhausted));
        assert_eq!(flow.attempts_remaining(), 0);
        assert!(flow.submit(credential()).is_err());
    }

    #[test]
    fn forbidden_clears_cache_and_is_terminal_while_tls_never_retries() {
        let store = FakeStore::default();
        let mut flow = AuthFlow::new(store, RetryPolicy::default());
        let parsed = challenge("https://dav.example.test/a", None);
        assert!(matches!(
            flow.begin(&parsed).unwrap(),
            AuthAction::Prompt(_)
        ));
        flow.set_remember_device(true).unwrap();
        flow.submit(credential()).unwrap();
        assert_eq!(
            flow.resolve(Err(AuthFailure::Forbidden)).unwrap(),
            AuthAction::Failed(AuthFailure::Forbidden)
        );
        assert!(store_value(&flow).is_none());

        let mut flow = AuthFlow::new(FakeStore::default(), RetryPolicy::default());
        assert!(matches!(
            flow.begin(&parsed).unwrap(),
            AuthAction::Prompt(_)
        ));
        flow.set_remember_device(true).unwrap();
        flow.submit(credential()).unwrap();
        assert_eq!(
            flow.resolve(Err(AuthFailure::TlsCertificate)).unwrap(),
            AuthAction::Failed(AuthFailure::TlsCertificate)
        );
        assert_eq!(flow.attempts_remaining(), 2);
        assert!(store_value(&flow).is_some());
    }

    #[test]
    fn cancel_stops_prompt_and_attempt_without_keeping_secrets() {
        let mut flow = AuthFlow::new(FakeStore::default(), RetryPolicy::default());
        let parsed = challenge("ftp://host/a", None);
        assert!(matches!(
            flow.begin(&parsed).unwrap(),
            AuthAction::Prompt(_)
        ));
        assert!(flow.cancel());
        assert_eq!(flow.state(), AuthState::Cancelled);
        assert!(flow.pending().is_none());
        assert!(flow.submit(credential()).is_err());
        assert!(!flow.cancel());

        assert!(matches!(
            flow.begin(&parsed).unwrap(),
            AuthAction::Prompt(_)
        ));
        flow.submit(credential()).unwrap();
        assert!(flow.cancel());
        assert_eq!(
            flow.resolve(Ok(())).unwrap_err(),
            AuthError::NoActiveAttempt
        );
        assert!(!format!("{flow:?}").contains(SECRET));
    }

    #[test]
    fn smb_is_delegated_without_a_prompt_or_a_store_key() {
        let mut flow = AuthFlow::new(FakeStore::default(), RetryPolicy::default());
        let parsed = AuthChallenge::new(AuthScheme::Smb, "server", None).unwrap();
        assert_eq!(
            parsed,
            challenge("smb://user:s3cr3t@server/share/movie.mkv", None)
        );
        let action = flow.begin(&parsed).unwrap();
        assert_eq!(
            action,
            AuthAction::Delegated {
                display_host: "smb://server/…".to_owned()
            }
        );
        assert!(flow.pending().is_none());
        assert_eq!(flow.resolve(Ok(())).unwrap(), AuthAction::Done);
    }

    #[test]
    fn keys_are_stable_isolated_and_free_of_realm_text() {
        let key =
            CredentialKey::new(AuthScheme::Webdav, "Media.Example.Test.", Some("Cameras")).unwrap();
        assert_eq!(
            key,
            CredentialKey::new(AuthScheme::Webdav, "media.example.test", Some("Cameras")).unwrap()
        );
        assert_ne!(
            key,
            CredentialKey::new(AuthScheme::Http, "media.example.test", Some("Cameras")).unwrap()
        );
        assert_ne!(
            key,
            CredentialKey::new(AuthScheme::Webdav, "other.example.test", Some("Cameras")).unwrap()
        );
        assert_ne!(
            key,
            CredentialKey::new(AuthScheme::Webdav, "media.example.test", Some("Other")).unwrap()
        );
        assert_ne!(
            key,
            CredentialKey::new(AuthScheme::Webdav, "media.example.test", None).unwrap()
        );
        assert!(!key.as_str().contains("Cameras"));
        assert!(key
            .as_str()
            .starts_with("network-auth/v1/webdav/media.example.test/"));
        assert_eq!(
            CredentialKey::new(AuthScheme::Rtsp, "[2001:db8::1]", None)
                .unwrap()
                .as_str(),
            "network-auth/v1/rtsp/[2001:db8::1]/cbf29ce484222325"
        );
        assert!(CredentialKey::new(AuthScheme::Smb, "bad host", None).is_err());
    }

    #[test]
    fn redaction_covers_credentials_prompts_actions_and_errors() {
        let credential = credential();
        for shown in [
            format!("{credential}"),
            format!("{credential:?}"),
            format!("{}", AuthError::InvalidCredential),
            format!("{:?}", AuthError::Store(CredentialError::InvalidKey)),
            format!("{}", AuthError::from(CredentialError::NotFound)),
            format!("{:?}", AuthAction::UseCredential(credential.clone())),
            format!(
                "{}",
                AuthFailure::from_detail("401 Unauthorized for s3cr3t")
            ),
        ] {
            assert!(!shown.contains(SECRET), "{shown}");
            assert!(!shown.contains("alice"), "{shown}");
        }
        let prompt = PendingPrompt {
            scheme: AuthScheme::Ftp,
            method: AuthMethod::Password,
            display_host: "ftp://host/…".to_owned(),
            realm_hint: Some("Cameras".to_owned()),
            attempts_remaining: 3,
            remember_device: false,
        };
        assert!(!format!("{prompt}").contains(SECRET));
        assert!(!format!("{prompt:?}").contains(SECRET));
    }

    #[test]
    fn backoff_is_bounded_and_tls_is_never_retried() {
        let policy = RetryPolicy::new(4, Duration::from_millis(10), Duration::from_millis(40));
        assert_eq!(policy.backoff(1), Duration::from_millis(10));
        assert_eq!(policy.backoff(2), Duration::from_millis(20));
        assert_eq!(policy.backoff(3), Duration::from_millis(40));
        assert_eq!(policy.backoff(9), Duration::from_millis(40));
        assert!(!policy.allows(AuthFailure::TlsCertificate));
        assert!(!policy.allows(AuthFailure::Forbidden));
        assert!(!policy.allows(AuthFailure::Cancelled));
        assert!(policy.allows(AuthFailure::Unauthorized));
        assert_eq!(
            RetryPolicy::new(0, Duration::ZERO, Duration::ZERO).max_attempts,
            1
        );
    }

    #[test]
    fn active_flow_rejects_a_second_begin() {
        let mut flow = AuthFlow::new(FakeStore::default(), RetryPolicy::default());
        let parsed = challenge("http://host/a", None);
        assert!(matches!(
            flow.begin(&parsed).unwrap(),
            AuthAction::Prompt(_)
        ));
        assert_eq!(flow.begin(&parsed).unwrap_err(), AuthError::Busy);
    }

    fn store_value<S: CredentialStore>(flow: &AuthFlow<S>) -> Option<Credential> {
        flow.key
            .as_ref()
            .and_then(|key| flow.store.get(key).expect("fake store never fails"))
    }
}

//! UI-free provider configuration model.
//!
//! This module holds only flags and classifications: no API secret, no HTTP
//! request and no credential-store call ever enters it. A credential adapter
//! injects key *presence* through [`KeyPresenceSource`], the connection test is a
//! pure state machine driven by caller-supplied timestamps, and metadata
//! precedence decides which source may supply each field. The types are serde
//! friendly so they can live in `settings.json` without ever carrying a secret.

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Deserializer, Serialize};

use crate::credentials::TARGET_PREFIX;

/// Online providers Nova can enrich from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    /// TMDB v3; a key is required.
    Tmdb,
    /// TVDB user key; optional, so a missing key only disables this provider.
    Tvdb,
}

impl Provider {
    pub const ALL: [Self; 2] = [Self::Tmdb, Self::Tvdb];

    /// Credential key suffix. The secret itself is only ever read by the
    /// credential layer, never by this module.
    pub fn credential_target(self) -> &'static str {
        match self {
            Self::Tmdb => "tmdb-v3",
            Self::Tvdb => "tvdb-userkey",
        }
    }

    /// Full Windows Credential Manager target name, e.g. `nova-player/tmdb-v3`.
    pub fn credential_target_name(self) -> String {
        format!("{TARGET_PREFIX}{}", self.credential_target())
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Tmdb => "TMDB",
            Self::Tvdb => "TVDB",
        }
    }
}

impl fmt::Display for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Everything the library ever learns about a stored key. No variant holds a
/// secret, so this is safe to persist, log and render.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum KeyPresence {
    /// A well-shaped key is stored.
    Configured,
    /// No key is stored.
    #[default]
    Missing,
    /// A key is stored but fails the shape check.
    InvalidFormat,
}

impl KeyPresence {
    pub fn is_configured(self) -> bool {
        self == Self::Configured
    }
}

impl fmt::Display for KeyPresence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Configured => "configured",
            Self::Missing => "missing",
            Self::InvalidFormat => "invalid format",
        })
    }
}

/// Reasons a key can fail validation. Messages never echo the rejected text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyFormatError {
    Empty,
    TooShort { min: usize },
    TooLong { max: usize },
    InvalidCharset,
}

impl fmt::Display for KeyFormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("key is empty"),
            Self::TooShort { min } => write!(f, "key is shorter than {min} characters"),
            Self::TooLong { max } => write!(f, "key is longer than {max} characters"),
            Self::InvalidCharset => f.write_str("key has characters outside the allowed set"),
        }
    }
}

impl std::error::Error for KeyFormatError {}

/// Bounds and allowed characters for a provider key. These are shape checks
/// only; correctness is proven by the connection test, not here.
const TMDB_KEY_MIN: usize = 16;
const TMDB_KEY_MAX: usize = 128;
const TVDB_KEY_MIN: usize = 16;
const TVDB_KEY_MAX: usize = 256;

/// Check a borrowed key's shape and return only a status. The key is never
/// cloned into a result, error, log line or serialized field.
pub fn validate_key(provider: Provider, key: &str) -> Result<(), KeyFormatError> {
    let (min, max) = match provider {
        Provider::Tmdb => (TMDB_KEY_MIN, TMDB_KEY_MAX),
        Provider::Tvdb => (TVDB_KEY_MIN, TVDB_KEY_MAX),
    };
    if key.is_empty() {
        return Err(KeyFormatError::Empty);
    }
    if key.len() < min {
        return Err(KeyFormatError::TooShort { min });
    }
    if key.len() > max {
        return Err(KeyFormatError::TooLong { max });
    }
    if !key
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(KeyFormatError::InvalidCharset);
    }
    Ok(())
}

/// Convert a validation result into the only key fact the model stores.
pub fn presence_from_validation(result: Result<(), KeyFormatError>) -> KeyPresence {
    match result {
        Ok(()) => KeyPresence::Configured,
        Err(_) => KeyPresence::InvalidFormat,
    }
}

/// Presence-only credential boundary. An adapter reads the real store and
/// returns just a classification; the secret never crosses this trait.
pub trait KeyPresenceSource: Send + Sync {
    fn presence(&self, target: &str) -> KeyPresence;
}

/// Relative artwork quality. The transport layer maps this to a provider token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ArtworkSize {
    Small,
    #[default]
    Medium,
    Large,
    Original,
}

impl ArtworkSize {
    pub fn label(self) -> &'static str {
        match self {
            Self::Small => "small",
            Self::Medium => "medium",
            Self::Large => "large",
            Self::Original => "original",
        }
    }
}

impl fmt::Display for ArtworkSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// How aggressively the worker paces requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RateLimitMode {
    #[default]
    Conservative,
    Standard,
}

impl RateLimitMode {
    pub fn max_requests_per_second(self) -> u32 {
        match self {
            Self::Conservative => 2,
            Self::Standard => 5,
        }
    }
}

/// Persisted flags for one provider. Deliberately contains no key field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderSettings {
    pub enabled: bool,
    pub language: String,
    pub artwork_size: ArtworkSize,
    /// Always false: NSFW enrichment is not offered. Deserialization forces
    /// this to false even if an older settings file claims otherwise.
    #[serde(deserialize_with = "force_false")]
    pub include_adult: bool,
    pub rate_limit: RateLimitMode,
}

impl Default for ProviderSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            language: "en-US".to_owned(),
            artwork_size: ArtworkSize::Medium,
            include_adult: false,
            rate_limit: RateLimitMode::Conservative,
        }
    }
}

fn force_false<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    bool::deserialize(deserializer)?;
    Ok(false)
}

/// Safe categories for a failed connection test. No status text, URL or key is
/// retained, so these can be logged and displayed verbatim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestErrorKind {
    Auth,
    Rate,
    Network,
    Server,
}

impl TestErrorKind {
    pub fn retryable(self) -> bool {
        matches!(self, Self::Rate | Self::Network | Self::Server)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auth => "authentication failed",
            Self::Rate => "rate limited",
            Self::Network => "network unavailable",
            Self::Server => "provider server error",
        }
    }
}

impl fmt::Display for TestErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Classify an HTTP status without keeping the response. `None` means the
/// status is not one of the safe categories (a transport failure uses
/// [`TestErrorKind::Network`] directly).
pub fn classify_status(status: u16) -> Option<TestErrorKind> {
    match status {
        401 | 403 => Some(TestErrorKind::Auth),
        429 => Some(TestErrorKind::Rate),
        500..=599 => Some(TestErrorKind::Server),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TestPhase {
    #[default]
    Idle,
    Testing,
    Ok,
    Failed,
}

/// A token tying an incoming result to the attempt that produced it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Attempt(u64);

/// Result of recording a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailOutcome {
    /// The attempt was no longer current; nothing changed.
    Stale,
    /// A transient failure; retry with this fresh attempt token.
    Retry(Attempt),
    /// Terminal failure; the state is `Failed`.
    Terminal,
}

/// Maximum number of automatic retries after a transient failure.
pub const MAX_RETRIES: u32 = 2;

/// Pure connection-test state machine. All timestamps are supplied by the
/// caller, so no clock is read here and results are deterministic in tests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionTest {
    phase: TestPhase,
    seq: u64,
    started_at: Option<u64>,
    finished_at: Option<u64>,
    last_error: Option<TestErrorKind>,
    retries_used: u32,
}

impl Default for ConnectionTest {
    fn default() -> Self {
        Self {
            phase: TestPhase::Idle,
            seq: 0,
            started_at: None,
            finished_at: None,
            last_error: None,
            retries_used: 0,
        }
    }
}

impl ConnectionTest {
    pub fn phase(&self) -> TestPhase {
        self.phase
    }

    pub fn last_error(&self) -> Option<TestErrorKind> {
        self.last_error
    }

    pub fn retries_used(&self) -> u32 {
        self.retries_used
    }

    /// Milliseconds since the current attempt started, if it has a timestamp.
    pub fn elapsed(&self, now: u64) -> Option<u64> {
        self.started_at.and_then(|start| now.checked_sub(start))
    }

    /// How long the last completed attempt took.
    pub fn last_duration(&self) -> Option<u64> {
        match (self.started_at, self.finished_at) {
            (Some(start), Some(end)) => end.checked_sub(start),
            _ => None,
        }
    }

    /// Start a fresh test cycle. The token must be passed back with the result.
    pub fn begin(&mut self, now: u64) -> Attempt {
        self.seq = self.seq.wrapping_add(1);
        self.retries_used = 0;
        self.phase = TestPhase::Testing;
        self.started_at = Some(now);
        self.finished_at = None;
        self.last_error = None;
        Attempt(self.seq)
    }

    /// Accept a success only from the current attempt.
    pub fn succeed(&mut self, attempt: Attempt, now: u64) -> bool {
        if !self.is_current(attempt) {
            return false;
        }
        self.phase = TestPhase::Ok;
        self.finished_at = Some(now);
        self.last_error = None;
        true
    }

    /// Record a classified failure. Auth failures are terminal; transient ones
    /// get at most [`MAX_RETRIES`] retries, each with its own attempt token.
    pub fn fail(&mut self, attempt: Attempt, kind: TestErrorKind, now: u64) -> FailOutcome {
        if !self.is_current(attempt) {
            return FailOutcome::Stale;
        }
        self.finished_at = Some(now);
        self.last_error = Some(kind);
        if kind.retryable() && self.retries_used < MAX_RETRIES {
            self.retries_used += 1;
            self.seq = self.seq.wrapping_add(1);
            self.phase = TestPhase::Testing;
            self.started_at = Some(now);
            self.finished_at = None;
            FailOutcome::Retry(Attempt(self.seq))
        } else {
            self.phase = TestPhase::Failed;
            FailOutcome::Terminal
        }
    }

    /// Return to idle, clearing results but keeping the attempt counter so
    /// in-flight results still cannot be applied to a new cycle.
    pub fn reset(&mut self) {
        self.phase = TestPhase::Idle;
        self.started_at = None;
        self.finished_at = None;
        self.last_error = None;
        self.retries_used = 0;
    }

    fn is_current(&self, attempt: Attempt) -> bool {
        self.phase == TestPhase::Testing && attempt.0 == self.seq
    }
}

/// A metadata field whose source is decided by precedence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetadataField {
    Title,
    OriginalTitle,
    Year,
    Overview,
    Genres,
    Poster,
    Backdrop,
}

impl MetadataField {
    pub const ALL: [Self; 7] = [
        Self::Title,
        Self::OriginalTitle,
        Self::Year,
        Self::Overview,
        Self::Genres,
        Self::Poster,
        Self::Backdrop,
    ];
}

/// Which source supplies a resolved field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Resolution {
    /// User-pinned value; never touched automatically.
    Manual,
    /// Local NFO/filename value; authoritative while present.
    Local,
    /// Provider value filling a gap or refreshed later.
    Provider,
    /// No value available from any source.
    Absent,
}

/// Local values are authoritative, manual pins beat everything, and provider
/// values are only used where no local or manual value exists. A later provider
/// refresh may overwrite only a field that is currently provider-sourced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PrecedencePolicy {
    /// Fields the user edited explicitly.
    pub manual: BTreeSet<MetadataField>,
    /// Fields providers may supply (all of them by default).
    pub provider_fields: BTreeSet<MetadataField>,
}

impl Default for PrecedencePolicy {
    fn default() -> Self {
        Self {
            manual: BTreeSet::new(),
            provider_fields: BTreeSet::from(MetadataField::ALL),
        }
    }
}

impl PrecedencePolicy {
    pub fn pin(&mut self, field: MetadataField) {
        self.manual.insert(field);
    }

    pub fn unpin(&mut self, field: MetadataField) {
        self.manual.remove(&field);
    }

    /// Decide the source for one field.
    pub fn resolve(
        &self,
        field: MetadataField,
        local_present: bool,
        provider_available: bool,
        provider_present: bool,
    ) -> Resolution {
        if self.manual.contains(&field) {
            return Resolution::Manual;
        }
        if local_present {
            return Resolution::Local;
        }
        if provider_available && provider_present && self.provider_fields.contains(&field) {
            return Resolution::Provider;
        }
        Resolution::Absent
    }

    /// Whether automatic enrichment may replace the current value. Only a
    /// provider-sourced, non-pinned field can be refreshed automatically.
    pub fn may_overwrite(&self, field: MetadataField, current: Resolution) -> bool {
        current == Resolution::Provider && !self.manual.contains(&field)
    }
}

/// Per-provider connection state, kept alongside the flags.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionState {
    pub tmdb: ConnectionTest,
    pub tvdb: ConnectionTest,
}

impl ConnectionState {
    pub fn get(&self, provider: Provider) -> &ConnectionTest {
        match provider {
            Provider::Tmdb => &self.tmdb,
            Provider::Tvdb => &self.tvdb,
        }
    }

    pub fn get_mut(&mut self, provider: Provider) -> &mut ConnectionTest {
        match provider {
            Provider::Tmdb => &mut self.tmdb,
            Provider::Tvdb => &mut self.tvdb,
        }
    }
}

/// Complete provider configuration. Safe to serialize into settings: it holds
/// flags, presences and state-machine data, never a secret.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderConfig {
    pub tmdb: ProviderSettings,
    pub tvdb: ProviderSettings,
    pub precedence: PrecedencePolicy,
    pub connection: ConnectionState,
}

impl ProviderConfig {
    pub fn settings(&self, provider: Provider) -> &ProviderSettings {
        match provider {
            Provider::Tmdb => &self.tmdb,
            Provider::Tvdb => &self.tvdb,
        }
    }

    pub fn settings_mut(&mut self, provider: Provider) -> &mut ProviderSettings {
        match provider {
            Provider::Tmdb => &mut self.tmdb,
            Provider::Tvdb => &mut self.tvdb,
        }
    }

    /// Key presence reported by the injected credential view.
    pub fn key_presence(&self, provider: Provider, source: &dyn KeyPresenceSource) -> KeyPresence {
        source.presence(&provider.credential_target_name())
    }

    /// A provider contributes metadata only when it is enabled and its key is
    /// well-shaped. TVDB's key is optional, so `Missing` simply skips TVDB.
    pub fn enrichment_enabled(&self, provider: Provider, source: &dyn KeyPresenceSource) -> bool {
        self.settings(provider).enabled && self.key_presence(provider, source).is_configured()
    }

    /// True when no provider can contribute, so callers must keep the library
    /// strictly local-only (NFO, tags, filename and local artwork).
    pub fn is_local_only(&self, source: &dyn KeyPresenceSource) -> bool {
        Provider::ALL
            .iter()
            .all(|provider| !self.enrichment_enabled(*provider, source))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    const SECRET: &str = "S3cr3t-TMDB-key-that-must-never-leak";
    const TVDB_SECRET: &str = "TVD8-user-key-do-not-log";

    /// View over in-memory keys. Secrets stay here; only classifications leave.
    #[derive(Default)]
    struct FakePresence {
        keys: BTreeMap<String, String>,
    }

    impl FakePresence {
        fn with(entries: &[(Provider, Option<&str>)]) -> Self {
            let mut keys = BTreeMap::new();
            for (provider, key) in entries {
                if let Some(key) = key {
                    assert!(validate_key(*provider, key).is_ok());
                    keys.insert(provider.credential_target_name(), (*key).to_owned());
                }
            }
            Self { keys }
        }
    }

    impl KeyPresenceSource for FakePresence {
        fn presence(&self, target: &str) -> KeyPresence {
            let provider = Provider::ALL
                .iter()
                .find(|provider| provider.credential_target_name() == target)
                .copied()
                .unwrap_or(Provider::Tmdb);
            match self.keys.get(target) {
                None => KeyPresence::Missing,
                Some(key) => presence_from_validation(validate_key(provider, key)),
            }
        }
    }

    fn all_keys_present() -> FakePresence {
        FakePresence::with(&[
            (Provider::Tmdb, Some(SECRET)),
            (Provider::Tvdb, Some(TVDB_SECRET)),
        ])
    }

    /// Returns a fixed classification for every target.
    struct FixedPresence(KeyPresence);

    impl KeyPresenceSource for FixedPresence {
        fn presence(&self, _target: &str) -> KeyPresence {
            self.0
        }
    }

    fn expect_retry(outcome: FailOutcome) -> Attempt {
        match outcome {
            FailOutcome::Retry(attempt) => attempt,
            other => panic!("expected retry, got {other:?}"),
        }
    }

    #[test]
    fn key_shape_validation_reports_status_without_echoing_the_key() {
        for provider in Provider::ALL {
            assert_eq!(validate_key(provider, ""), Err(KeyFormatError::Empty));
            assert_eq!(
                validate_key(provider, &"a".repeat(15)),
                Err(KeyFormatError::TooShort { min: 16 })
            );
            assert_eq!(validate_key(provider, SECRET), Ok(()));
            assert_eq!(validate_key(provider, TVDB_SECRET), Ok(()));

            for bad in [
                "has spaces in this key",
                "a/b?api_key=secret-value",
                "line\nbreak in key",
                "****************",
            ] {
                let error = validate_key(provider, bad).unwrap_err();
                assert_eq!(error, KeyFormatError::InvalidCharset);
                assert!(!error.to_string().contains(bad));
            }
        }
        assert_eq!(
            validate_key(Provider::Tmdb, &"a".repeat(TMDB_KEY_MAX + 1)),
            Err(KeyFormatError::TooLong { max: TMDB_KEY_MAX })
        );
        assert_eq!(
            validate_key(Provider::Tvdb, &"a".repeat(TVDB_KEY_MAX + 1)),
            Err(KeyFormatError::TooLong { max: TVDB_KEY_MAX })
        );
    }

    #[test]
    fn presence_states_come_from_optional_keys_and_validation() {
        assert_eq!(
            presence_from_validation(validate_key(Provider::Tmdb, SECRET)),
            KeyPresence::Configured
        );
        assert_eq!(
            presence_from_validation(validate_key(Provider::Tmdb, "bad!")),
            KeyPresence::InvalidFormat
        );
        assert_eq!(
            presence_from_validation(validate_key(Provider::Tmdb, "")),
            KeyPresence::InvalidFormat
        );

        let keys = FakePresence::with(&[(Provider::Tmdb, Some(SECRET))]);
        assert_eq!(
            keys.presence(&Provider::Tmdb.credential_target_name()),
            KeyPresence::Configured
        );
        assert_eq!(
            keys.presence(&Provider::Tvdb.credential_target_name()),
            KeyPresence::Missing
        );
    }

    #[test]
    fn malformed_key_is_reported_as_invalid_format() {
        let config = ProviderConfig::default();
        let malformed = FixedPresence(presence_from_validation(validate_key(
            Provider::Tmdb,
            "bad!",
        )));
        assert_eq!(
            config.key_presence(Provider::Tmdb, &malformed),
            KeyPresence::InvalidFormat
        );
        assert!(!config.enrichment_enabled(Provider::Tmdb, &malformed));
    }

    #[test]
    fn credential_targets_are_stable_and_distinct() {
        assert_eq!(Provider::Tmdb.credential_target(), "tmdb-v3");
        assert_eq!(Provider::Tvdb.credential_target(), "tvdb-userkey");
        assert_eq!(
            Provider::Tmdb.credential_target_name(),
            "nova-player/tmdb-v3"
        );
        assert_eq!(
            Provider::Tvdb.credential_target_name(),
            "nova-player/tvdb-userkey"
        );
        assert_ne!(
            Provider::Tmdb.credential_target_name(),
            Provider::Tvdb.credential_target_name()
        );
    }

    #[test]
    fn no_secret_appears_in_debug_display_or_json() {
        let config = ProviderConfig::default();
        let keys = all_keys_present();
        assert_eq!(
            config.key_presence(Provider::Tmdb, &keys),
            KeyPresence::Configured
        );

        let json = serde_json::to_string(&config).unwrap();
        let debug = format!("{config:?}");
        let pretty = serde_json::to_string_pretty(&config).unwrap();
        for surface in [json.as_str(), debug.as_str(), pretty.as_str()] {
            assert!(!surface.contains(SECRET));
            assert!(!surface.contains(TVDB_SECRET));
            assert!(!surface.contains("api_key"));
        }
        let round_trip: ProviderConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(round_trip, config);

        for provider in Provider::ALL {
            assert!(!config
                .key_presence(provider, &keys)
                .to_string()
                .contains(SECRET));
        }
        assert!(!format!("{:?}", validate_key(Provider::Tmdb, SECRET)).contains(SECRET));
        assert!(!classify_status(401).unwrap().to_string().contains(SECRET));
    }

    #[test]
    fn enable_disable_language_size_rate_limit_and_forced_no_adult() {
        let mut config = ProviderConfig::default();
        assert!(!config.tmdb.enabled);
        assert!(!config.tvdb.enabled);
        assert_eq!(config.tmdb.language, "en-US");
        assert_eq!(config.tmdb.artwork_size, ArtworkSize::Medium);
        assert_eq!(config.tmdb.rate_limit.max_requests_per_second(), 2);

        let tmdb = config.settings_mut(Provider::Tmdb);
        tmdb.enabled = true;
        tmdb.language = "fr-FR".to_owned();
        tmdb.artwork_size = ArtworkSize::Large;
        tmdb.rate_limit = RateLimitMode::Standard;
        assert!(config.tmdb.enabled);
        assert_eq!(config.settings(Provider::Tmdb).language, "fr-FR");
        assert_eq!(
            config.settings(Provider::Tmdb).artwork_size.label(),
            "large"
        );
        assert_eq!(
            config
                .settings(Provider::Tmdb)
                .rate_limit
                .max_requests_per_second(),
            5
        );
        assert!(!config.settings(Provider::Tmdb).include_adult);

        config.settings_mut(Provider::Tmdb).enabled = false;
        assert!(!config.settings(Provider::Tmdb).enabled);
        config.settings_mut(Provider::Tvdb).enabled = true;
        assert!(config.settings(Provider::Tvdb).enabled);

        let parsed: ProviderSettings =
            serde_json::from_str(r#"{"enabled":true,"include_adult":true,"language":"de"}"#)
                .unwrap();
        assert!(parsed.enabled);
        assert_eq!(parsed.language, "de");
        assert!(!parsed.include_adult);
        assert_eq!(ArtworkSize::Original.to_string(), "original");
    }

    #[test]
    fn connection_test_transitions_and_bounded_retries() {
        let mut test = ConnectionTest::default();
        assert_eq!(test.phase(), TestPhase::Idle);
        assert_eq!(test.elapsed(100), None);

        let attempt = test.begin(100);
        assert_eq!(test.phase(), TestPhase::Testing);
        assert_eq!(test.elapsed(150), Some(50));
        assert!(test.succeed(attempt, 160));
        assert_eq!(test.phase(), TestPhase::Ok);
        assert_eq!(test.last_duration(), Some(60));
        assert_eq!(test.last_error(), None);

        let attempt = test.begin(200);
        assert_eq!(
            test.fail(attempt, TestErrorKind::Auth, 210),
            FailOutcome::Terminal
        );
        assert_eq!(test.phase(), TestPhase::Failed);
        assert_eq!(test.last_error(), Some(TestErrorKind::Auth));
        assert_eq!(test.retries_used(), 0);
        assert!(!TestErrorKind::Auth.retryable());

        let attempt = test.begin(300);
        let retry = expect_retry(test.fail(attempt, TestErrorKind::Network, 310));
        assert_eq!(test.retries_used(), 1);
        assert_eq!(test.phase(), TestPhase::Testing);
        let retry = expect_retry(test.fail(retry, TestErrorKind::Rate, 320));
        assert_eq!(test.retries_used(), 2);
        assert_eq!(
            test.fail(retry, TestErrorKind::Server, 330),
            FailOutcome::Terminal
        );
        assert_eq!(test.phase(), TestPhase::Failed);
        assert_eq!(test.retries_used(), MAX_RETRIES);

        let attempt = test.begin(400);
        assert_eq!(test.retries_used(), 0, "begin resets the retry budget");
        let retry = expect_retry(test.fail(attempt, TestErrorKind::Server, 410));
        let retry = expect_retry(test.fail(retry, TestErrorKind::Server, 420));
        assert_eq!(
            test.fail(retry, TestErrorKind::Server, 430),
            FailOutcome::Terminal
        );

        assert_eq!(classify_status(401), Some(TestErrorKind::Auth));
        assert_eq!(classify_status(403), Some(TestErrorKind::Auth));
        assert_eq!(classify_status(429), Some(TestErrorKind::Rate));
        assert_eq!(classify_status(503), Some(TestErrorKind::Server));
        assert_eq!(classify_status(200), None);

        test.reset();
        assert_eq!(test.phase(), TestPhase::Idle);
        assert_eq!(test.last_error(), None);
        assert_eq!(test.elapsed(500), None);
    }

    #[test]
    fn stale_connection_results_are_rejected() {
        let mut test = ConnectionTest::default();
        let first = test.begin(10);
        let second = test.begin(20);
        assert!(
            !test.succeed(first, 30),
            "older attempt must not mark success"
        );
        assert_eq!(test.phase(), TestPhase::Testing);
        assert_eq!(
            test.fail(first, TestErrorKind::Auth, 30),
            FailOutcome::Stale
        );
        assert_eq!(test.last_error(), None);

        assert!(test.succeed(second, 40));
        assert_eq!(test.phase(), TestPhase::Ok);
        assert_eq!(test.last_duration(), Some(20));

        // A reset invalidates even the most recent token.
        let attempt = test.begin(50);
        test.reset();
        assert!(!test.succeed(attempt, 60));
        assert_eq!(test.phase(), TestPhase::Idle);
    }

    #[test]
    fn precedence_manual_beats_local_beats_provider_without_auto_overwrites() {
        let mut policy = PrecedencePolicy::default();
        let field = MetadataField::Title;

        assert_eq!(policy.resolve(field, true, true, true), Resolution::Local);
        assert_eq!(
            policy.resolve(field, false, true, true),
            Resolution::Provider
        );
        assert_eq!(
            policy.resolve(field, false, false, true),
            Resolution::Absent
        );
        assert_eq!(
            policy.resolve(field, false, true, false),
            Resolution::Absent
        );
        assert!(!policy.may_overwrite(field, Resolution::Local));

        policy.pin(field);
        assert_eq!(policy.resolve(field, true, true, true), Resolution::Manual);
        assert_eq!(policy.resolve(field, false, true, true), Resolution::Manual);
        assert!(!policy.may_overwrite(field, Resolution::Provider));

        policy.unpin(field);
        assert!(policy.may_overwrite(field, Resolution::Provider));
        policy.provider_fields.remove(&field);
        assert_eq!(policy.resolve(field, false, true, true), Resolution::Absent);

        let baseline = PrecedencePolicy::default();
        assert_eq!(baseline.provider_fields.len(), MetadataField::ALL.len());
        assert!(baseline.manual.is_empty());
        assert_eq!(
            baseline.resolve(MetadataField::Genres, false, true, true),
            Resolution::Provider
        );
    }

    #[test]
    fn missing_or_disabled_keys_keep_the_library_local_only() {
        let config = ProviderConfig::default();
        let no_keys = FakePresence::default();
        assert!(config.is_local_only(&no_keys));
        assert!(!config.enrichment_enabled(Provider::Tmdb, &no_keys));

        let keys = all_keys_present();
        assert!(
            config.is_local_only(&keys),
            "opt-in providers are off by default"
        );

        let mut enabled = config.clone();
        enabled.settings_mut(Provider::Tmdb).enabled = true;
        assert!(!enabled.is_local_only(&keys));
        assert!(enabled.enrichment_enabled(Provider::Tmdb, &keys));
        assert!(!enabled.enrichment_enabled(Provider::Tvdb, &keys));

        // A stored but malformed key must not enable a provider.
        let malformed = FixedPresence(KeyPresence::InvalidFormat);
        assert!(enabled.is_local_only(&malformed));

        // Only TVDB enabled: a missing TVDB key still leaves the library local.
        let mut tvdb_only = config;
        tvdb_only.settings_mut(Provider::Tvdb).enabled = true;
        assert!(!tvdb_only.is_local_only(&keys));
        assert!(tvdb_only.is_local_only(&no_keys));
    }
}

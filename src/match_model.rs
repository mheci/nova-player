//! UI-, network- and storage-free manual metadata match model.
//!
//! The library index owns persistence and providers own HTTP; this module only
//! decides which candidate belongs to a local item. Provider keys, API URLs and
//! NFO sidecars never enter the model, so its display strings cannot leak a
//! secret. Local NFO/artwork remain authoritative; an exact provider ID beats
//! title similarity and ambiguous titles stay in `NeedsMatch` until a user
//! confirms one.

use std::fmt;

use crate::library::LibraryItem;
pub use crate::library::MediaKind;

/// Longest accepted title, in bytes.
pub const MAX_TITLE_BYTES: usize = 256;
/// Longest accepted numeric provider ID, in digits.
pub const MAX_ID_LEN: usize = 20;
/// Minimum rank for a fuzzy automatic match (an exact local ID always wins).
pub const AUTO_MIN_SCORE: i32 = 6_000;
/// A fuzzy winner must beat the runner-up by at least this much.
pub const AUTO_MIN_MARGIN: i32 = 1_000;
/// Minimum reported confidence for an automatic fuzzy match.
pub const AUTO_MIN_CONFIDENCE: u8 = 70;

const SCORE_EXACT_ID: i32 = 1_000_000;
const SCORE_TITLE: i32 = 10_000;
const SCORE_YEAR: i32 = 5_000;
const SCORE_PARTIAL_TITLE: i32 = 1_000;
const SCORE_EPISODE_NUMBER: i32 = 3_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Provider {
    Tmdb,
    Tvdb,
}

impl Provider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tmdb => "tmdb",
            Self::Tvdb => "tvdb",
        }
    }

    /// Only the two providers Nova enriches from are accepted; IMDb and NFO
    /// `<uniqueid>` types such as `unknown` are ignored.
    pub fn parse(value: &str) -> Option<Self> {
        if value.eq_ignore_ascii_case("tmdb") {
            Some(Self::Tmdb)
        } else if value.eq_ignore_ascii_case("tvdb") {
            Some(Self::Tvdb)
        } else {
            None
        }
    }
}

impl fmt::Display for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProviderId {
    pub provider: Provider,
    /// Numeric TMDB/TVDB ID; URLs, credentials and other text are rejected.
    pub id: String,
}

impl ProviderId {
    pub fn new(provider: Provider, id: impl Into<String>) -> Result<Self, MatchError> {
        let id = id.into();
        validate_id(&id)?;
        Ok(Self { provider, id })
    }

    /// Parse one `(type, value)` pair from local metadata. Invalid pairs are
    /// skipped rather than failing the whole item.
    pub fn parse(provider: &str, id: &str) -> Option<Self> {
        Self::new(Provider::parse(provider)?, id).ok()
    }

    /// Safe, URL-free identity for logs and UI rows.
    pub fn label(&self) -> String {
        format!("{}:{}", self.provider, self.id)
    }
}

impl fmt::Display for ProviderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.provider, self.id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchError {
    UnsafeText,
    InvalidId,
    InvalidConfidence,
    KindMismatch,
    NotOffered,
}

impl fmt::Display for MatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsafeText => f.write_str("title contains control characters or URL/secret data"),
            Self::InvalidId => f.write_str("provider ID must be 1-20 digits"),
            Self::InvalidConfidence => f.write_str("confidence must be between 0 and 100"),
            Self::KindMismatch => f.write_str("candidate kind differs from the local item"),
            Self::NotOffered => f.write_str("candidate is not in the current match list"),
        }
    }
}

impl std::error::Error for MatchError {}

/// The item as seen by the matcher. Filled from local metadata only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalItem {
    pub kind: MediaKind,
    pub title: String,
    pub show_title: Option<String>,
    pub year: Option<u32>,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub provider_ids: Vec<ProviderId>,
}

impl LocalItem {
    pub fn from_library(item: &LibraryItem) -> Self {
        let meta = &item.metadata;
        Self {
            kind: item.kind,
            title: meta
                .title
                .as_deref()
                .and_then(|title| safe_title(title).ok())
                .unwrap_or_else(|| "Unknown".to_owned()),
            show_title: meta
                .show_title
                .as_deref()
                .and_then(|title| safe_title(title).ok()),
            year: meta.year,
            season: meta.season,
            episode: meta.episode,
            provider_ids: meta
                .provider_ids
                .iter()
                .filter_map(|(provider, id)| ProviderId::parse(provider, id))
                .collect(),
        }
    }
}

/// One provider offer. Only validated candidates enter a match list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchCandidate {
    pub key: ProviderId,
    pub title: String,
    pub year: Option<u32>,
    pub kind: MediaKind,
    pub confidence: u8,
    pub show_title: Option<String>,
    pub season: Option<u32>,
    pub episode: Option<u32>,
}

impl MatchCandidate {
    pub fn new(
        key: ProviderId,
        title: impl Into<String>,
        year: Option<u32>,
        kind: MediaKind,
        confidence: u8,
    ) -> Result<Self, MatchError> {
        let candidate = Self {
            key,
            title: title.into(),
            year,
            kind,
            confidence,
            show_title: None,
            season: None,
            episode: None,
        };
        candidate.validate()?;
        Ok(candidate)
    }

    /// Check that every rendered field is safe and already sanitised.
    pub fn validate(&self) -> Result<(), MatchError> {
        validate_id(&self.key.id)?;
        if safe_title(&self.title)? != self.title {
            return Err(MatchError::UnsafeText);
        }
        if let Some(show) = self.show_title.as_deref() {
            match safe_title(show) {
                Ok(safe) if safe == show => {}
                _ => return Err(MatchError::UnsafeText),
            }
        }
        if self.confidence > 100 {
            return Err(MatchError::InvalidConfidence);
        }
        Ok(())
    }

    /// Label for a picker row: sanitised title, year and numeric provider ID.
    pub fn label(&self) -> String {
        match self.year {
            Some(year) => format!("{} ({}) · {}", self.title, year, self.key),
            None => format!("{} · {}", self.title, self.key),
        }
    }
}

impl fmt::Display for MatchCandidate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchSource {
    Automatic,
    Manual,
}

impl MatchSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Automatic => "automatic",
            Self::Manual => "manual",
        }
    }
}

impl fmt::Display for MatchSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum MatchState {
    #[default]
    NeedsMatch,
    Matched {
        key: ProviderId,
        source: MatchSource,
    },
}

impl MatchState {
    pub fn source(&self) -> Option<MatchSource> {
        match self {
            Self::NeedsMatch => None,
            Self::Matched { source, .. } => Some(*source),
        }
    }
}

/// Current match and the last offered candidate. A manual match with no
/// candidate in the current list is stale, but the override is still kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveMatch {
    pub key: ProviderId,
    pub source: MatchSource,
    pub candidate: Option<MatchCandidate>,
}

impl ActiveMatch {
    pub fn is_stale(&self) -> bool {
        self.candidate.is_none()
    }

    pub fn label(&self) -> String {
        match (&self.candidate, self.is_stale()) {
            (Some(candidate), _) => format!("{} [{}]", candidate, self.source),
            (None, true) => format!("{} [{} · unavailable]", self.key, self.source),
            _ => format!("{} [{}]", self.key, self.source),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RankedCandidate {
    pub candidate: MatchCandidate,
    pub score: i32,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct CandidateFilter<'a> {
    pub query: &'a str,
    pub provider: Option<Provider>,
    /// Defaults to the local item's kind so movies and episodes never mix.
    pub kind: Option<MediaKind>,
    pub year: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchModel {
    item: LocalItem,
    candidates: Vec<MatchCandidate>,
    state: MatchState,
}

impl MatchModel {
    pub fn new(item: LocalItem) -> Self {
        Self {
            item,
            candidates: Vec::new(),
            state: MatchState::NeedsMatch,
        }
    }

    pub fn from_library(item: &LibraryItem) -> Self {
        Self::new(LocalItem::from_library(item))
    }

    pub fn item(&self) -> &LocalItem {
        &self.item
    }

    pub fn candidates(&self) -> &[MatchCandidate] {
        &self.candidates
    }

    pub fn state(&self) -> &MatchState {
        &self.state
    }

    /// Replace the offered candidates after a provider refresh. Invalid offers
    /// are dropped, duplicates keep the highest-confidence entry, automatic
    /// matches are recomputed, and a manual override is never overwritten.
    pub fn refresh(&mut self, incoming: impl IntoIterator<Item = MatchCandidate>) {
        let mut accepted: Vec<MatchCandidate> = Vec::new();
        for candidate in incoming {
            if candidate.validate().is_err() {
                continue;
            }
            match accepted.iter_mut().find(|other| other.key == candidate.key) {
                Some(existing) if existing.confidence < candidate.confidence => {
                    *existing = candidate
                }
                Some(_) => {}
                None => accepted.push(candidate),
            }
        }
        self.candidates = accepted;
        if self.state.source() != Some(MatchSource::Manual) {
            self.state = Self::auto_state(&self.item, &self.candidates);
        }
    }

    /// Search, filter and rank the currently accepted candidates.
    pub fn search(&self, filter: &CandidateFilter<'_>) -> Vec<RankedCandidate> {
        let query = normalize_title(filter.query);
        let kind = filter.kind.unwrap_or(self.item.kind);
        let mut ranked: Vec<RankedCandidate> = self
            .candidates
            .iter()
            .filter(|candidate| candidate.kind == kind)
            .filter(|candidate| filter.provider.is_none_or(|p| p == candidate.key.provider))
            .filter(|candidate| filter.year.is_none_or(|year| candidate.year == Some(year)))
            .filter(|candidate| {
                query.is_empty()
                    || normalize_title(&candidate.title).contains(&query)
                    || candidate
                        .show_title
                        .as_deref()
                        .is_some_and(|show| normalize_title(show).contains(&query))
            })
            .filter_map(|candidate| {
                score(&self.item, candidate).map(|score| RankedCandidate {
                    candidate: candidate.clone(),
                    score,
                })
            })
            .collect();
        ranked.sort_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| a.candidate.key.cmp(&b.candidate.key))
        });
        ranked
    }

    /// Manually confirm a candidate. It must still be offered, must be a valid
    /// TMDB/TVDB numeric ID, and its kind must match the local item.
    pub fn confirm(&mut self, candidate: &MatchCandidate) -> Result<(), MatchError> {
        candidate.validate()?;
        if candidate.kind != self.item.kind {
            return Err(MatchError::KindMismatch);
        }
        let key = self
            .candidates
            .iter()
            .find(|offered| offered.key == candidate.key && offered.kind == candidate.kind)
            .map(|offered| offered.key.clone())
            .ok_or(MatchError::NotOffered)?;
        self.state = MatchState::Matched {
            key,
            source: MatchSource::Manual,
        };
        Ok(())
    }

    /// Return to `NeedsMatch`, dropping both automatic and manual matches.
    pub fn clear(&mut self) {
        self.state = MatchState::NeedsMatch;
    }

    pub fn active(&self) -> Option<ActiveMatch> {
        match &self.state {
            MatchState::NeedsMatch => None,
            MatchState::Matched { key, source } => Some(ActiveMatch {
                key: key.clone(),
                source: *source,
                candidate: self.candidates.iter().find(|c| &c.key == key).cloned(),
            }),
        }
    }

    fn auto_state(item: &LocalItem, candidates: &[MatchCandidate]) -> MatchState {
        let mut ranked: Vec<(i32, &MatchCandidate)> = candidates
            .iter()
            .filter_map(|candidate| score(item, candidate).map(|score| (score, candidate)))
            .collect();
        ranked.sort_by(|(score_a, a), (score_b, b)| {
            score_b.cmp(score_a).then_with(|| a.key.cmp(&b.key))
        });
        let Some(&(top_score, top)) = ranked.first() else {
            return MatchState::NeedsMatch;
        };

        // A local provider ID is authoritative: it outranks any fuzzy score.
        // Two different exact IDs with equal rank are ambiguous, not a guess.
        let exact: Vec<&ProviderId> = ranked
            .iter()
            .map(|(_, candidate)| &candidate.key)
            .filter(|key| item.provider_ids.contains(key))
            .collect();
        if !exact.is_empty() {
            let tied = exact.iter().any(|key| {
                **key != top.key
                    && ranked
                        .iter()
                        .any(|(score, c)| *score == top_score && &c.key == *key)
            });
            return if tied {
                MatchState::NeedsMatch
            } else {
                MatchState::Matched {
                    key: top.key.clone(),
                    source: MatchSource::Automatic,
                }
            };
        }

        if top_score < AUTO_MIN_SCORE || top.confidence < AUTO_MIN_CONFIDENCE {
            return MatchState::NeedsMatch;
        }
        let ambiguous = ranked
            .iter()
            .skip(1)
            .any(|(score, _)| top_score - score < AUTO_MIN_MARGIN);
        if ambiguous {
            MatchState::NeedsMatch
        } else {
            MatchState::Matched {
                key: top.key.clone(),
                source: MatchSource::Automatic,
            }
        }
    }
}

fn validate_id(id: &str) -> Result<(), MatchError> {
    if id.is_empty() || id.len() > MAX_ID_LEN || !id.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(MatchError::InvalidId);
    }
    Ok(())
}

/// Strip control characters, then reject anything resembling a URL or a
/// credential. Errors never echo the rejected text back to the caller.
fn safe_title(value: &str) -> Result<String, MatchError> {
    let mut text = String::with_capacity(value.len());
    for ch in value.chars() {
        if !ch.is_control() {
            text.push(ch);
        }
    }
    let text = text.trim();
    let lower = text.to_ascii_lowercase();
    if text.is_empty()
        || text.len() > MAX_TITLE_BYTES
        || text.contains("://")
        || text.contains('@')
        || lower.contains("api_key")
        || lower.contains("apikey=")
        || lower.contains("token=")
        || lower.contains("secret=")
    {
        return Err(MatchError::UnsafeText);
    }
    Ok(text.to_owned())
}

fn normalize_title(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut pending_space = false;
    for ch in value.chars() {
        if ch.is_alphanumeric() {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.extend(ch.to_lowercase());
        } else {
            pending_space = true;
        }
    }
    out
}

/// Rank one offered candidate. `None` means it is not a legal match for this
/// item; a lower score means a worse match.
fn score(item: &LocalItem, candidate: &MatchCandidate) -> Option<i32> {
    if candidate.kind == MediaKind::Other || candidate.kind != item.kind {
        return None;
    }
    let mut score = if item.provider_ids.contains(&candidate.key) {
        SCORE_EXACT_ID
    } else {
        0
    };

    // For episodes the show name is the identity, not the episode title.
    let local_primary = if item.kind == MediaKind::Episode {
        item.show_title.as_deref().unwrap_or(&item.title)
    } else {
        &item.title
    };
    let offered_primary = if candidate.kind == MediaKind::Episode {
        candidate.show_title.as_deref().unwrap_or(&candidate.title)
    } else {
        &candidate.title
    };
    let local = normalize_title(local_primary);
    let offered = normalize_title(offered_primary);
    if local == offered {
        score += SCORE_TITLE;
    } else if !local.is_empty()
        && !offered.is_empty()
        && (local.contains(&offered) || offered.contains(&local))
    {
        score += SCORE_PARTIAL_TITLE;
    }

    match (item.year, candidate.year) {
        (Some(local_year), Some(offered_year)) if local_year == offered_year => score += SCORE_YEAR,
        (Some(_), Some(_)) => score -= SCORE_YEAR,
        _ => {}
    }

    if item.kind == MediaKind::Episode {
        for (local_number, offered_number) in [
            (item.season, candidate.season),
            (item.episode, candidate.episode),
        ] {
            match (local_number, offered_number) {
                (Some(local_number), Some(offered_number)) if local_number == offered_number => {
                    score += SCORE_EPISODE_NUMBER
                }
                (Some(_), Some(_)) => score -= SCORE_EPISODE_NUMBER,
                _ => {}
            }
        }
    }

    Some(score + i32::from(candidate.confidence))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(title: &str, year: Option<u32>, kind: MediaKind, ids: &[(&str, &str)]) -> LocalItem {
        LocalItem {
            kind,
            title: title.to_owned(),
            show_title: if kind == MediaKind::Episode {
                Some(title.to_owned())
            } else {
                None
            },
            year,
            season: None,
            episode: None,
            provider_ids: ids
                .iter()
                .filter_map(|(provider, id)| ProviderId::parse(provider, id))
                .collect(),
        }
    }

    fn candidate(
        provider: Provider,
        id: &str,
        title: &str,
        year: Option<u32>,
        kind: MediaKind,
        confidence: u8,
    ) -> MatchCandidate {
        MatchCandidate::new(
            ProviderId::new(provider, id).unwrap(),
            title,
            year,
            kind,
            confidence,
        )
        .unwrap()
    }

    #[test]
    fn exact_id_wins_over_higher_confidence_fuzzy_match() {
        let mut model = MatchModel::new(item(
            "Arrival",
            Some(2016),
            MediaKind::Movie,
            &[("tmdb", "329865")],
        ));
        let exact = candidate(
            Provider::Tmdb,
            "329865",
            "Arrival",
            Some(2016),
            MediaKind::Movie,
            20,
        );
        let fuzzy = candidate(
            Provider::Tmdb,
            "42",
            "Arrival",
            Some(2016),
            MediaKind::Movie,
            100,
        );
        model.refresh([fuzzy.clone(), exact.clone()]);

        let active = model.active().unwrap();
        assert_eq!(active.source, MatchSource::Automatic);
        assert_eq!(active.key, exact.key);
        assert_eq!(
            model.search(&CandidateFilter::default())[0].candidate.key,
            exact.key
        );
    }

    #[test]
    fn ambiguous_title_is_needs_match_until_year_disambiguates() {
        let first = candidate(
            Provider::Tmdb,
            "1",
            "The Array",
            Some(2021),
            MediaKind::Movie,
            95,
        );
        let second = candidate(
            Provider::Tvdb,
            "2",
            "The Array",
            Some(2011),
            MediaKind::Movie,
            95,
        );

        let mut ambiguous = MatchModel::new(item("The Array", None, MediaKind::Movie, &[]));
        ambiguous.refresh([first.clone(), second.clone()]);
        assert_eq!(ambiguous.state(), &MatchState::NeedsMatch);
        assert_eq!(ambiguous.search(&CandidateFilter::default()).len(), 2);

        let mut resolved = MatchModel::new(item("The Array", Some(2021), MediaKind::Movie, &[]));
        resolved.refresh([first.clone(), second.clone()]);
        assert_eq!(resolved.active().unwrap().key, first.key);

        let mut wrong_year = MatchModel::new(item("The Array", Some(1999), MediaKind::Movie, &[]));
        wrong_year.refresh([first, second]);
        assert_eq!(wrong_year.state(), &MatchState::NeedsMatch);
    }

    #[test]
    fn manual_override_survives_refresh_and_clear_resets() {
        let mut model = MatchModel::new(item("Arrival", Some(2016), MediaKind::Movie, &[]));
        let first = candidate(
            Provider::Tmdb,
            "1",
            "Arrival",
            Some(2016),
            MediaKind::Movie,
            90,
        );
        let second = candidate(
            Provider::Tvdb,
            "2",
            "Arrival",
            Some(2016),
            MediaKind::Movie,
            90,
        );
        model.refresh([first.clone(), second.clone()]);
        assert_eq!(model.state(), &MatchState::NeedsMatch);

        model.confirm(&second).unwrap();
        assert_eq!(model.state().source(), Some(MatchSource::Manual));
        assert_eq!(model.active().unwrap().key, second.key);

        let fresh = candidate(
            Provider::Tmdb,
            "3",
            "Other",
            Some(2020),
            MediaKind::Movie,
            99,
        );
        model.refresh([fresh.clone()]);
        let active = model.active().unwrap();
        assert_eq!(active.source, MatchSource::Manual);
        assert_eq!(active.key, second.key);
        assert!(active.is_stale());

        model.refresh([fresh, second.clone()]);
        assert!(!model.active().unwrap().is_stale());

        model.clear();
        assert_eq!(model.state(), &MatchState::NeedsMatch);
        assert!(model.active().is_none());
    }

    #[test]
    fn wrong_provider_kind_and_id_are_rejected() {
        let mut model = MatchModel::new(item("Severance", None, MediaKind::Episode, &[]));
        let mut episode = candidate(
            Provider::Tvdb,
            "123",
            "Severance",
            None,
            MediaKind::Episode,
            85,
        );
        episode.show_title = Some("Severance".to_owned());
        episode.season = Some(1);
        episode.episode = Some(2);
        model.refresh([episode.clone()]);
        assert_eq!(model.active().unwrap().key, episode.key);

        let movie = candidate(
            Provider::Tmdb,
            "123",
            "Severance",
            None,
            MediaKind::Movie,
            100,
        );
        assert_eq!(model.confirm(&movie), Err(MatchError::KindMismatch));
        let wrong_provider = candidate(
            Provider::Tmdb,
            "123",
            "Severance",
            None,
            MediaKind::Episode,
            100,
        );
        assert_eq!(model.confirm(&wrong_provider), Err(MatchError::NotOffered));
        let wrong_id = candidate(
            Provider::Tvdb,
            "999",
            "Severance",
            None,
            MediaKind::Episode,
            100,
        );
        assert_eq!(model.confirm(&wrong_id), Err(MatchError::NotOffered));
        assert_eq!(model.active().unwrap().key, episode.key);

        assert!(Provider::parse("imdb").is_none());
        assert!(ProviderId::parse("imdb", "tt123").is_none());
        assert!(ProviderId::new(Provider::Tmdb, "123456789012345678901").is_err());
    }

    #[test]
    fn stale_candidate_refresh_drops_invalid_offers_and_updates_automatic() {
        let mut model = MatchModel::new(item("Old Title", Some(2001), MediaKind::Movie, &[]));
        let old = candidate(
            Provider::Tmdb,
            "10",
            "Old Title",
            Some(2001),
            MediaKind::Movie,
            95,
        );
        model.refresh([old.clone()]);
        assert_eq!(model.active().unwrap().key, old.key);

        let fresh = candidate(
            Provider::Tvdb,
            "20",
            "Old Title",
            Some(2001),
            MediaKind::Movie,
            95,
        );
        assert!(ProviderId::new(Provider::Tmdb, "https://provider.invalid/key").is_err());

        model.refresh([fresh.clone()]);
        assert_eq!(model.active().unwrap().key, fresh.key);

        model.confirm(&fresh).unwrap();
        model.refresh([]);
        let active = model.active().unwrap();
        assert_eq!(active.key, fresh.key);
        assert_eq!(active.source, MatchSource::Manual);
        assert!(active.is_stale());
        assert!(model.candidates().is_empty());
    }

    #[test]
    fn display_labels_never_contain_urls_or_secrets() {
        let injected = "Arrival https://api.example/3/movie?api_key=SECRET";
        assert!(MatchCandidate::new(
            ProviderId::new(Provider::Tmdb, "1").unwrap(),
            injected,
            None,
            MediaKind::Movie,
            90,
        )
        .is_err());
        assert!(ProviderId::new(Provider::Tmdb, "https://api.example/3?api_key=SECRET").is_err());

        let safe = candidate(
            Provider::Tmdb,
            "1",
            "Arrival",
            Some(2016),
            MediaKind::Movie,
            90,
        );
        let label = safe.label();
        assert!(label.contains("Arrival"));
        assert!(label.contains("tmdb:1"));
        assert!(!label.contains("http"));
        assert!(!label.contains("SECRET"));
    }

    #[test]
    fn search_filters_query_provider_kind_year_and_ranks() {
        let mut model = MatchModel::new(item("The Matrix", Some(1999), MediaKind::Movie, &[]));
        let good = candidate(
            Provider::Tmdb,
            "603",
            "The Matrix",
            Some(1999),
            MediaKind::Movie,
            80,
        );
        let other_year = candidate(
            Provider::Tvdb,
            "1",
            "The Matrix",
            Some(2003),
            MediaKind::Movie,
            100,
        );
        let episode = candidate(
            Provider::Tmdb,
            "2",
            "The Matrix",
            Some(1999),
            MediaKind::Episode,
            100,
        );
        model.refresh([other_year.clone(), episode.clone(), good.clone()]);

        let all = model.search(&CandidateFilter::default());
        assert_eq!(all.len(), 2, "episode candidate must be filtered out");
        assert_eq!(all[0].candidate.key, good.key);
        assert!(all[0].score > all[1].score);

        let tvdb = model.search(&CandidateFilter {
            provider: Some(Provider::Tvdb),
            ..Default::default()
        });
        assert_eq!(tvdb.len(), 1);
        assert_eq!(tvdb[0].candidate.key, other_year.key);

        let by_year = model.search(&CandidateFilter {
            year: Some(1999),
            ..Default::default()
        });
        assert_eq!(by_year.len(), 1);
        assert_eq!(by_year[0].candidate.key, good.key);

        let by_query = model.search(&CandidateFilter {
            query: "matrix",
            ..Default::default()
        });
        assert_eq!(by_query.len(), 2);
        assert!(model
            .search(&CandidateFilter {
                query: "nonexistent",
                ..Default::default()
            })
            .is_empty());
    }
}

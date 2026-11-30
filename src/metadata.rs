//! Provider-independent metadata boundaries.
//!
//! Provider data stays separate from local metadata. Enrichment accessors use
//! local NFO, tag, and filename values first and only fill gaps.

pub mod http;
pub mod tmdb;
pub mod tvdb;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderId {
    Tmdb,
    Tvdb,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MediaKind {
    Movie,
    Tv,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ExternalId {
    pub provider: ProviderId,
    pub kind: MediaKind,
    pub value: String,
}

impl ExternalId {
    pub fn new(provider: ProviderId, kind: MediaKind, value: impl Into<String>) -> Self {
        Self {
            provider,
            kind,
            value: value.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataQuery {
    pub kind: MediaKind,
    pub title: Option<String>,
    pub year: Option<i32>,
    pub external_ids: Vec<ExternalId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderMetadata {
    pub external_id: ExternalId,
    pub title: Option<String>,
    pub original_title: Option<String>,
    pub year: Option<i32>,
    pub overview: Option<String>,
    pub genres: Vec<String>,
    /// Provider-relative artwork path, resolved with provider configuration later.
    pub poster_path: Option<String>,
    /// Provider-relative artwork path, resolved with provider configuration later.
    pub backdrop_path: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchConfidence {
    ExactId,
    TitleYear,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MetadataMatch {
    Matched {
        metadata: ProviderMetadata,
        confidence: MatchConfidence,
    },
    NoMatch,
    Ambiguous,
}

pub use crate::library::LocalMetadata;

/// Local values remain intact; provider values are available separately and as
/// accessors only where local data is missing.
#[derive(Debug, Clone, PartialEq)]
pub struct MetadataEnrichment {
    pub local: LocalMetadata,
    pub provider: ProviderMetadata,
    pub confidence: MatchConfidence,
}

impl MetadataEnrichment {
    pub fn from_match(local: LocalMetadata, matched: MetadataMatch) -> Option<Self> {
        match matched {
            MetadataMatch::Matched {
                metadata,
                confidence,
            } => Some(Self {
                local,
                provider: metadata,
                confidence,
            }),
            MetadataMatch::NoMatch | MetadataMatch::Ambiguous => None,
        }
    }

    pub fn title(&self) -> Option<&str> {
        preferred_text(&self.local.title, &self.provider.title)
    }

    pub fn original_title(&self) -> Option<&str> {
        provider_text(&self.provider.original_title)
    }

    pub fn year(&self) -> Option<i32> {
        self.local
            .year
            .and_then(|year| i32::try_from(year).ok())
            .or(self.provider.year)
    }

    pub fn overview(&self) -> Option<&str> {
        preferred_text(&self.local.plot, &self.provider.overview)
    }

    pub fn genres(&self) -> &[String] {
        if self.local.genres.is_empty() {
            &self.provider.genres
        } else {
            &self.local.genres
        }
    }

    pub fn poster_path(&self) -> Option<&str> {
        provider_text(&self.provider.poster_path)
    }

    pub fn backdrop_path(&self) -> Option<&str> {
        provider_text(&self.provider.backdrop_path)
    }
}

fn provider_text(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|value| !value.trim().is_empty())
}

fn preferred_text<'a>(local: &'a Option<String>, provider: &'a Option<String>) -> Option<&'a str> {
    local
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| provider.as_deref().filter(|value| !value.trim().is_empty()))
}

/// Blocking provider boundary. Callers run implementations off the UI thread
/// and keep local metadata unchanged when a call returns an error.
pub trait MetadataProvider: Send + Sync {
    fn provider_id(&self) -> ProviderId;
    fn search(&self, query: &MetadataQuery) -> Result<Vec<ProviderMetadata>, String>;
    fn details(&self, external_id: &ExternalId) -> Result<ProviderMetadata, String>;
}

#[cfg(test)]
mod tests {
    use super::{
        ExternalId, LocalMetadata, MatchConfidence, MediaKind, MetadataEnrichment, MetadataMatch,
        ProviderId, ProviderMetadata,
    };

    fn provider_metadata() -> ProviderMetadata {
        ProviderMetadata {
            external_id: ExternalId::new(ProviderId::Tmdb, MediaKind::Movie, "603"),
            title: Some("The Matrix".into()),
            original_title: Some("The Matrix".into()),
            year: Some(1999),
            overview: Some("Provider overview".into()),
            genres: vec!["Action".into()],
            poster_path: Some("/matrix.jpg".into()),
            backdrop_path: Some("/matrix-backdrop.jpg".into()),
        }
    }

    #[test]
    fn enrichment_preserves_local_values_and_fills_only_gaps() {
        let local = LocalMetadata {
            title: Some("Local filename title".into()),
            show_title: Some("Local show".into()),
            year: None,
            plot: Some("Local NFO overview".into()),
            genres: vec!["Local genre".into()],
            artwork: vec!["local-poster.jpg".into()],
            ..Default::default()
        };
        let enrichment = MetadataEnrichment::from_match(
            local.clone(),
            MetadataMatch::Matched {
                metadata: provider_metadata(),
                confidence: MatchConfidence::TitleYear,
            },
        )
        .unwrap();

        assert_eq!(enrichment.local, local);
        assert_eq!(enrichment.title(), Some("Local filename title"));
        assert_eq!(enrichment.original_title(), Some("The Matrix"));
        assert_eq!(enrichment.year(), Some(1999));
        assert_eq!(enrichment.overview(), Some("Local NFO overview"));
        assert_eq!(enrichment.genres(), &["Local genre".to_owned()]);
        assert_eq!(enrichment.poster_path(), Some("/matrix.jpg"));
        assert_eq!(enrichment.backdrop_path(), Some("/matrix-backdrop.jpg"));
        assert_eq!(
            enrichment.local.artwork,
            vec![std::path::PathBuf::from("local-poster.jpg")]
        );
        assert_eq!(enrichment.provider.title.as_deref(), Some("The Matrix"));
    }

    #[test]
    fn enrichment_preserves_local_year() {
        let local = LocalMetadata {
            year: Some(2024),
            ..Default::default()
        };
        let enrichment = MetadataEnrichment::from_match(
            local,
            MetadataMatch::Matched {
                metadata: provider_metadata(),
                confidence: MatchConfidence::TitleYear,
            },
        )
        .unwrap();

        assert_eq!(enrichment.year(), Some(2024));
    }

    #[test]
    fn missing_and_ambiguous_matches_do_not_create_enrichment() {
        let local = LocalMetadata {
            title: Some("Keep me".into()),
            ..LocalMetadata::default()
        };
        for matched in [MetadataMatch::NoMatch, MetadataMatch::Ambiguous] {
            assert!(MetadataEnrichment::from_match(local.clone(), matched).is_none());
        }
    }
}

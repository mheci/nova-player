//! TMDB v3 JSON parsing and conservative candidate matching.
//!
//! This module performs no network requests and holds no credentials.

use serde::Deserialize;

use super::{
    ExternalId, MatchConfidence, MediaKind, MetadataMatch, MetadataQuery, ProviderId,
    ProviderMetadata,
};

#[derive(Debug, Clone, Deserialize)]
pub struct SearchPage<T> {
    pub page: u32,
    pub results: Vec<T>,
    pub total_pages: u32,
    pub total_results: u64,
}

pub type MovieSearchResponse = SearchPage<MovieSearchResult>;
pub type TvSearchResponse = SearchPage<TvSearchResult>;

#[derive(Debug, Clone, Deserialize)]
pub struct MovieSearchResult {
    pub id: u64,
    pub title: Option<String>,
    pub original_title: Option<String>,
    pub release_date: Option<String>,
    pub overview: Option<String>,
    pub poster_path: Option<String>,
    pub backdrop_path: Option<String>,
    #[serde(default)]
    pub genre_ids: Vec<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TvSearchResult {
    pub id: u64,
    pub name: Option<String>,
    pub original_name: Option<String>,
    pub first_air_date: Option<String>,
    pub overview: Option<String>,
    pub poster_path: Option<String>,
    pub backdrop_path: Option<String>,
    #[serde(default)]
    pub genre_ids: Vec<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Genre {
    pub id: u64,
    pub name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MovieDetails {
    pub id: u64,
    pub title: Option<String>,
    pub original_title: Option<String>,
    pub release_date: Option<String>,
    pub overview: Option<String>,
    pub poster_path: Option<String>,
    pub backdrop_path: Option<String>,
    #[serde(default)]
    pub genres: Vec<Genre>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TvDetails {
    pub id: u64,
    pub name: Option<String>,
    pub original_name: Option<String>,
    pub first_air_date: Option<String>,
    pub overview: Option<String>,
    pub poster_path: Option<String>,
    pub backdrop_path: Option<String>,
    #[serde(default)]
    pub genres: Vec<Genre>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ImageConfiguration {
    pub base_url: String,
    pub secure_base_url: String,
    #[serde(default)]
    pub poster_sizes: Vec<String>,
    #[serde(default)]
    pub backdrop_sizes: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Configuration {
    pub images: ImageConfiguration,
}

pub fn parse_movie_search(json: &str) -> Result<MovieSearchResponse, serde_json::Error> {
    serde_json::from_str(json)
}

pub fn parse_tv_search(json: &str) -> Result<TvSearchResponse, serde_json::Error> {
    serde_json::from_str(json)
}

pub fn parse_movie_details(json: &str) -> Result<MovieDetails, serde_json::Error> {
    serde_json::from_str(json)
}

pub fn parse_tv_details(json: &str) -> Result<TvDetails, serde_json::Error> {
    serde_json::from_str(json)
}

pub fn parse_configuration(json: &str) -> Result<Configuration, serde_json::Error> {
    serde_json::from_str(json)
}

/// Exact IDs win. Otherwise a unique normalized title must have a candidate year
/// within one year of the query. Missing years, ties, and misses need manual review.
pub fn match_candidates(query: &MetadataQuery, candidates: &[ProviderMetadata]) -> MetadataMatch {
    let candidates: Vec<_> = candidates
        .iter()
        .filter(|candidate| {
            candidate.external_id.provider == ProviderId::Tmdb
                && candidate.external_id.kind == query.kind
        })
        .collect();

    let exact: Vec<_> = candidates
        .iter()
        .copied()
        .filter(|candidate| query.external_ids.contains(&candidate.external_id))
        .collect();
    if exact.len() == 1 {
        return matched(exact[0], MatchConfidence::ExactId);
    }
    if exact.len() > 1 {
        return MetadataMatch::Ambiguous;
    }

    let Some(title) = query
        .title
        .as_deref()
        .map(normalize_title)
        .filter(|title| !title.is_empty())
    else {
        return MetadataMatch::NoMatch;
    };
    let Some(query_year) = query.year else {
        return MetadataMatch::NoMatch;
    };
    let title_year: Vec<_> = candidates
        .into_iter()
        .filter(|candidate| {
            candidate
                .title
                .as_deref()
                .is_some_and(|candidate_title| normalize_title(candidate_title) == title)
                && candidate
                    .year
                    .is_some_and(|candidate_year| candidate_year.abs_diff(query_year) <= 1)
        })
        .collect();

    match title_year.as_slice() {
        [candidate] => matched(candidate, MatchConfidence::TitleYear),
        [] => MetadataMatch::NoMatch,
        _ => MetadataMatch::Ambiguous,
    }
}

fn matched(candidate: &ProviderMetadata, confidence: MatchConfidence) -> MetadataMatch {
    MetadataMatch::Matched {
        metadata: candidate.clone(),
        confidence,
    }
}

fn normalize_title(title: &str) -> String {
    let normalized: String = title
        .chars()
        .flat_map(char::to_lowercase)
        .map(|character| {
            if character.is_alphanumeric() {
                character
            } else {
                ' '
            }
        })
        .collect();
    normalized.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn year_from_date(date: Option<&str>) -> Option<i32> {
    date?.get(..4)?.parse().ok()
}

fn external_id(kind: MediaKind, id: u64) -> ExternalId {
    ExternalId::new(ProviderId::Tmdb, kind, id.to_string())
}

impl From<MovieSearchResult> for ProviderMetadata {
    fn from(result: MovieSearchResult) -> Self {
        Self {
            external_id: external_id(MediaKind::Movie, result.id),
            year: year_from_date(result.release_date.as_deref()),
            title: result.title,
            original_title: result.original_title,
            overview: result.overview,
            genres: Vec::new(),
            poster_path: result.poster_path,
            backdrop_path: result.backdrop_path,
        }
    }
}

impl From<TvSearchResult> for ProviderMetadata {
    fn from(result: TvSearchResult) -> Self {
        Self {
            external_id: external_id(MediaKind::Tv, result.id),
            year: year_from_date(result.first_air_date.as_deref()),
            title: result.name,
            original_title: result.original_name,
            overview: result.overview,
            genres: Vec::new(),
            poster_path: result.poster_path,
            backdrop_path: result.backdrop_path,
        }
    }
}

impl From<MovieDetails> for ProviderMetadata {
    fn from(details: MovieDetails) -> Self {
        Self {
            external_id: external_id(MediaKind::Movie, details.id),
            year: year_from_date(details.release_date.as_deref()),
            title: details.title,
            original_title: details.original_title,
            overview: details.overview,
            genres: details.genres.into_iter().map(|genre| genre.name).collect(),
            poster_path: details.poster_path,
            backdrop_path: details.backdrop_path,
        }
    }
}

impl From<TvDetails> for ProviderMetadata {
    fn from(details: TvDetails) -> Self {
        Self {
            external_id: external_id(MediaKind::Tv, details.id),
            year: year_from_date(details.first_air_date.as_deref()),
            title: details.name,
            original_title: details.original_name,
            overview: details.overview,
            genres: details.genres.into_iter().map(|genre| genre.name).collect(),
            poster_path: details.poster_path,
            backdrop_path: details.backdrop_path,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        match_candidates, parse_configuration, parse_movie_details, parse_movie_search,
        parse_tv_details, parse_tv_search, ExternalId, MediaKind, MetadataMatch, MetadataQuery,
        ProviderId, ProviderMetadata,
    };
    use crate::metadata::MatchConfidence;

    const MOVIE_SEARCH: &str = r#"{
        "page": 1,
        "results": [
            {
                "id": 603,
                "title": "The Matrix",
                "original_title": "The Matrix",
                "release_date": "1999-03-31",
                "overview": "A computer hacker learns the truth.",
                "poster_path": "/matrix.jpg",
                "backdrop_path": "/matrix-backdrop.jpg",
                "genre_ids": [28, 878],
                "adult": false,
                "popularity": 41.2,
                "vote_average": 8.2,
                "vote_count": 21000
            },
            {
                "id": 550,
                "title": "Fight Club",
                "original_title": "Fight Club",
                "release_date": "1999-10-15",
                "overview": null,
                "poster_path": null,
                "backdrop_path": null,
                "genre_ids": [18]
            }
        ],
        "total_pages": 1,
        "total_results": 2
    }"#;

    const TV_SEARCH: &str = r#"{
        "page": 1,
        "results": [
            {
                "id": 1396,
                "name": "Breaking Bad",
                "original_name": "Breaking Bad",
                "first_air_date": "2008-01-20",
                "overview": "A chemistry teacher turns to cooking methamphetamine.",
                "poster_path": "/breaking-bad.jpg",
                "backdrop_path": "/breaking-bad-backdrop.jpg",
                "genre_ids": [18, 80],
                "origin_country": ["US"]
            }
        ],
        "total_pages": 1,
        "total_results": 1
    }"#;

    fn movie_candidates() -> Vec<ProviderMetadata> {
        parse_movie_search(MOVIE_SEARCH)
            .unwrap()
            .results
            .into_iter()
            .map(ProviderMetadata::from)
            .collect()
    }

    fn movie_query(title: &str, year: i32) -> MetadataQuery {
        MetadataQuery {
            kind: MediaKind::Movie,
            title: Some(title.into()),
            year: Some(year),
            external_ids: Vec::new(),
        }
    }

    #[test]
    fn parses_movie_and_tv_search_fixtures() {
        let movies = movie_candidates();
        assert_eq!(movies.len(), 2);
        assert_eq!(movies[0].external_id.value, "603");
        assert_eq!(movies[0].external_id.provider, ProviderId::Tmdb);
        assert_eq!(movies[0].external_id.kind, MediaKind::Movie);
        assert_eq!(movies[0].title.as_deref(), Some("The Matrix"));
        assert_eq!(movies[0].year, Some(1999));
        assert_eq!(movies[0].poster_path.as_deref(), Some("/matrix.jpg"));
        assert_eq!(movies[1].overview, None);

        let shows: Vec<_> = parse_tv_search(TV_SEARCH)
            .unwrap()
            .results
            .into_iter()
            .map(ProviderMetadata::from)
            .collect();
        assert_eq!(shows.len(), 1);
        assert_eq!(shows[0].external_id.kind, MediaKind::Tv);
        assert_eq!(shows[0].title.as_deref(), Some("Breaking Bad"));
        assert_eq!(shows[0].year, Some(2008));
    }

    #[test]
    fn parses_movie_details_and_configuration_fixtures() {
        let metadata = ProviderMetadata::from(
            parse_movie_details(
                r#"{
                    "id": 603,
                    "title": "The Matrix",
                    "original_title": "The Matrix",
                    "release_date": "1999-03-31",
                    "overview": "A computer hacker learns the truth.",
                    "poster_path": "/matrix.jpg",
                    "backdrop_path": "/matrix-backdrop.jpg",
                    "genres": [
                        {"id": 28, "name": "Action"},
                        {"id": 878, "name": "Science Fiction"}
                    ],
                    "runtime": 136,
                    "status": "Released"
                }"#,
            )
            .unwrap(),
        );
        assert_eq!(metadata.external_id.value, "603");
        assert_eq!(metadata.year, Some(1999));
        assert_eq!(metadata.genres, ["Action", "Science Fiction"]);

        let configuration = parse_configuration(
            r#"{
                "images": {
                    "base_url": "http://image.tmdb.org/t/p/",
                    "secure_base_url": "https://image.tmdb.org/t/p/",
                    "poster_sizes": ["w92", "w342", "w500", "original"],
                    "backdrop_sizes": ["w300", "w780", "w1280", "original"],
                    "logo_sizes": ["w45", "original"],
                    "profile_sizes": ["w45", "original"],
                    "still_sizes": ["w92", "original"]
                },
                "change_keys": ["adult", "also_known_as"]
            }"#,
        )
        .unwrap();
        assert_eq!(
            configuration.images.secure_base_url,
            "https://image.tmdb.org/t/p/"
        );
        assert_eq!(
            configuration.images.poster_sizes,
            ["w92", "w342", "w500", "original"]
        );
        assert_eq!(
            configuration.images.backdrop_sizes,
            ["w300", "w780", "w1280", "original"]
        );
    }

    #[test]
    fn parses_tv_details_fixture() {
        let metadata = ProviderMetadata::from(
            parse_tv_details(
                r#"{
                    "id": 1396,
                    "name": "Breaking Bad",
                    "original_name": "Breaking Bad",
                    "first_air_date": "2008-01-20",
                    "overview": "A chemistry teacher turns to cooking methamphetamine.",
                    "poster_path": "/breaking-bad.jpg",
                    "backdrop_path": "/breaking-bad-backdrop.jpg",
                    "genres": [
                        {"id": 18, "name": "Drama"},
                        {"id": 80, "name": "Crime"}
                    ],
                    "number_of_seasons": 5,
                    "status": "Ended"
                }"#,
            )
            .unwrap(),
        );
        assert_eq!(metadata.external_id.value, "1396");
        assert_eq!(metadata.external_id.kind, MediaKind::Tv);
        assert_eq!(metadata.year, Some(2008));
        assert_eq!(metadata.genres, ["Drama", "Crime"]);
    }

    #[test]
    fn exact_provider_id_wins_over_title_and_year() {
        let query = MetadataQuery {
            external_ids: vec![ExternalId::new(ProviderId::Tmdb, MediaKind::Movie, "550")],
            ..movie_query("Completely different", 2024)
        };
        assert_eq!(
            match_candidates(&query, &movie_candidates()),
            MetadataMatch::Matched {
                metadata: movie_candidates().remove(1),
                confidence: MatchConfidence::ExactId,
            }
        );
    }

    #[test]
    fn normalized_title_matches_with_a_one_year_tolerance() {
        let matched = match_candidates(&movie_query("  THE matrix! ", 2000), &movie_candidates());
        assert_eq!(
            matched,
            MetadataMatch::Matched {
                metadata: movie_candidates().remove(0),
                confidence: MatchConfidence::TitleYear,
            }
        );
        assert_eq!(
            match_candidates(&movie_query("The Matrix", 2002), &movie_candidates()),
            MetadataMatch::NoMatch
        );
        assert_eq!(
            match_candidates(&movie_query("The Matrix", 1999), &[]),
            MetadataMatch::NoMatch
        );
    }

    #[test]
    fn title_year_ties_and_duplicate_exact_ids_are_ambiguous() {
        let candidates = movie_candidates();
        let duplicate = candidates[0].clone();
        assert_eq!(
            match_candidates(
                &movie_query("The Matrix", 1999),
                &[candidates[0].clone(), duplicate]
            ),
            MetadataMatch::Ambiguous
        );

        let mut same_title = candidates[0].clone();
        same_title.external_id = ExternalId::new(ProviderId::Tmdb, MediaKind::Movie, "604");
        same_title.year = Some(2000);
        assert_eq!(
            match_candidates(
                &movie_query("The Matrix", 1999),
                &[candidates[0].clone(), same_title]
            ),
            MetadataMatch::Ambiguous
        );
    }

    #[test]
    fn ids_are_scoped_by_provider_and_media_kind() {
        let candidates = movie_candidates();
        let wrong_provider = MetadataQuery {
            external_ids: vec![ExternalId::new(ProviderId::Tvdb, MediaKind::Movie, "603")],
            ..movie_query("Unrelated", 2024)
        };
        assert_eq!(
            match_candidates(&wrong_provider, &candidates),
            MetadataMatch::NoMatch
        );

        let wrong_kind = MetadataQuery {
            kind: MediaKind::Tv,
            external_ids: vec![ExternalId::new(ProviderId::Tmdb, MediaKind::Tv, "603")],
            title: Some("Unrelated".into()),
            year: Some(2024),
        };
        assert_eq!(
            match_candidates(&wrong_kind, &candidates),
            MetadataMatch::NoMatch
        );
    }

    #[test]
    fn parsers_reject_malformed_fixtures() {
        assert!(parse_movie_search("not json").is_err());
        assert!(parse_tv_search(r#"{"results": [{"id": "1396"}]}"#).is_err());
        assert!(parse_movie_details(r#"{"title": "Missing id"}"#).is_err());
        assert!(parse_tv_details(r#"{"id": 1396, "genres": [{}]}"#).is_err());
        assert!(parse_configuration("{}").is_err());
    }
}

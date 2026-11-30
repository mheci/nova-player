//! Pure library search, filter and sort model.
//!
//! Works only on [`SearchItem`] values: no database, GPUI, network or NFO
//! access. Filtering and ranking are driven by [`SearchQuery`]; callers own
//! watch state and play times and pass them in with the item.

use std::cmp::Ordering;
use std::path::PathBuf;

use crate::library::{LibraryItem, MediaKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LibraryFilter {
    #[default]
    All,
    Movies,
    Episodes,
    Unwatched,
    /// Items played at or after the given Unix timestamp.
    Recent(u64),
}

#[derive(Debug, Clone, Default)]
pub struct SearchQuery {
    pub text: String,
    pub filter: LibraryFilter,
    /// Inclusive lower bound for an item's year.
    pub year_from: Option<u32>,
    /// Inclusive upper bound for an item's year.
    pub year_to: Option<u32>,
}

impl SearchQuery {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Default::default()
        }
    }
}

/// Search input. `watched` and `last_played` (Unix seconds) are supplied by
/// the caller so this module stays free of storage concerns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchItem {
    pub path: PathBuf,
    pub kind: MediaKind,
    pub title: Option<String>,
    pub show_title: Option<String>,
    pub year: Option<u32>,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub genres: Vec<String>,
    pub watched: bool,
    pub last_played: Option<u64>,
}

impl SearchItem {
    pub fn from_library(item: &LibraryItem, watched: bool, last_played: Option<u64>) -> Self {
        Self {
            path: item.path.clone(),
            kind: item.kind,
            title: item.metadata.title.clone(),
            show_title: item.metadata.show_title.clone(),
            year: item.metadata.year,
            season: item.metadata.season,
            episode: item.metadata.episode,
            genres: item.metadata.genres.clone(),
            watched,
            last_played,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    pub item: SearchItem,
    /// Higher is more relevant; zero means the query matched no tokens (or was empty).
    pub relevance: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeasonGroup {
    pub season: Option<u32>,
    pub episodes: Vec<SearchHit>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeriesGroup {
    pub show_title: String,
    pub seasons: Vec<SeasonGroup>,
    /// Best relevance of any member episode.
    pub relevance: u32,
}

impl SeriesGroup {
    pub fn episode_count(&self) -> usize {
        self.seasons
            .iter()
            .map(|season| season.episodes.len())
            .sum()
    }

    fn year(&self) -> u32 {
        self.seasons
            .iter()
            .flat_map(|season| &season.episodes)
            .filter_map(|hit| hit.item.year)
            .min()
            .unwrap_or(u32::MAX)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchEntry {
    Series(SeriesGroup),
    Item(SearchHit),
}

impl SearchEntry {
    pub fn relevance(&self) -> u32 {
        match self {
            Self::Series(group) => group.relevance,
            Self::Item(hit) => hit.relevance,
        }
    }

    fn title(&self) -> &str {
        match self {
            Self::Series(group) => &group.show_title,
            Self::Item(hit) => hit.item.title.as_deref().unwrap_or(""),
        }
    }

    fn year(&self) -> u32 {
        match self {
            Self::Series(group) => group.year(),
            Self::Item(hit) => hit.item.year.unwrap_or(u32::MAX),
        }
    }

    fn sort_key(&self) -> String {
        match self {
            Self::Series(group) => normalize_key(&group.show_title),
            Self::Item(hit) => normalize_key(&hit.item.path.to_string_lossy()),
        }
    }
}

struct Scored {
    hit: SearchHit,
    index: usize,
}

impl Scored {
    fn into_hit(self) -> SearchHit {
        self.hit
    }
}

/// Flat results, sorted by relevance then title/year with stable tie-breakers.
pub fn search_flat(items: &[SearchItem], query: &SearchQuery) -> Vec<SearchHit> {
    scored_items(items, query)
        .into_iter()
        .map(Scored::into_hit)
        .collect()
}

/// Grouped results: episodes with a show title become series → season → episode
/// trees, everything else stays a flat entry. Both kinds share one ordering.
pub fn search_grouped(items: &[SearchItem], query: &SearchQuery) -> Vec<SearchEntry> {
    let mut series: Vec<(String, String, Vec<Scored>)> = Vec::new();
    let mut flat = Vec::new();
    for scored in scored_items(items, query) {
        if scored.hit.item.kind == MediaKind::Episode {
            if let Some(show) = scored
                .hit
                .item
                .show_title
                .as_deref()
                .filter(|title| !title.trim().is_empty())
            {
                let key = normalize_key(show);
                let title = show.to_owned();
                if let Some(group) = series.iter_mut().find(|group| group.0 == key) {
                    group.2.push(scored);
                } else {
                    series.push((key, title, vec![scored]));
                }
                continue;
            }
        }
        flat.push(scored);
    }

    let mut entries: Vec<SearchEntry> = series
        .into_iter()
        .map(|(_, show_title, episodes)| {
            let mut seasons: Vec<SeasonGroup> = Vec::new();
            for scored in episodes {
                let season = scored.hit.item.season;
                if let Some(group) = seasons.iter_mut().find(|group| group.season == season) {
                    group.episodes.push(scored.into_hit());
                } else {
                    seasons.push(SeasonGroup {
                        season,
                        episodes: vec![scored.into_hit()],
                    });
                }
            }
            seasons.sort_by_key(|season| season_order(season.season));
            let relevance = seasons
                .iter()
                .flat_map(|season| &season.episodes)
                .map(|hit| hit.relevance)
                .max()
                .unwrap_or(0);
            SearchEntry::Series(SeriesGroup {
                show_title,
                seasons,
                relevance,
            })
        })
        .collect();
    entries.extend(
        flat.into_iter()
            .map(Scored::into_hit)
            .map(SearchEntry::Item),
    );
    entries.sort_by(compare_entries);
    entries
}

fn scored_items(items: &[SearchItem], query: &SearchQuery) -> Vec<Scored> {
    let tokens = normalize_tokens(&query.text);
    let mut scored: Vec<Scored> = items
        .iter()
        .enumerate()
        .filter(|(_, item)| passes(item, query))
        .filter_map(|(index, item)| {
            score(item, &tokens).map(|relevance| Scored {
                hit: SearchHit {
                    item: item.clone(),
                    relevance,
                },
                index,
            })
        })
        .collect();
    scored.sort_by(|a, b| compare_hits(&a.hit, &b.hit).then_with(|| a.index.cmp(&b.index)));
    scored
}

fn passes(item: &SearchItem, query: &SearchQuery) -> bool {
    let kind_ok = match query.filter {
        LibraryFilter::All => true,
        LibraryFilter::Movies => item.kind == MediaKind::Movie,
        LibraryFilter::Episodes => item.kind == MediaKind::Episode,
        LibraryFilter::Unwatched => !item.watched,
        LibraryFilter::Recent(since) => item.last_played.is_some_and(|played| played >= since),
    };
    let year_ok = match (query.year_from, query.year_to) {
        (None, None) => true,
        (from, to) => item.year.is_some_and(|year| {
            from.is_none_or(|lower| year >= lower) && to.is_none_or(|upper| year <= upper)
        }),
    };
    kind_ok && year_ok
}

const EXACT: u32 = 100;
const PREFIX: u32 = 50;
const SUBSTRING: u32 = 20;

fn score(item: &SearchItem, tokens: &[String]) -> Option<u32> {
    let title = normalize_tokens(item.title.as_deref().unwrap_or(""));
    let show = normalize_tokens(item.show_title.as_deref().unwrap_or(""));
    let year = item
        .year
        .map(|year| vec![year.to_string()])
        .unwrap_or_default();
    let path = normalize_tokens(&item.path.to_string_lossy());
    let genres: Vec<Vec<String>> = item
        .genres
        .iter()
        .map(|genre| normalize_tokens(genre))
        .collect();

    let mut total = 0;
    for token in tokens {
        let mut best = field_score(&title, token) * 4;
        best = best.max(field_score(&show, token) * 3);
        best = best.max(field_score(&year, token) * 3);
        for genre in &genres {
            best = best.max(field_score(genre, token) * 2);
        }
        best = best.max(field_score(&path, token));
        if best == 0 {
            return None;
        }
        total += best;
    }
    Some(total)
}

fn field_score(field: &[String], token: &str) -> u32 {
    field
        .iter()
        .map(|candidate| {
            if candidate == token {
                EXACT
            } else if candidate.starts_with(token) {
                PREFIX
            } else if candidate.contains(token) {
                SUBSTRING
            } else {
                0
            }
        })
        .max()
        .unwrap_or(0)
}

/// Split on non-alphanumerics, case-fold and strip common Latin diacritics.
pub(crate) fn normalize_tokens(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in text.chars().flat_map(char::to_lowercase).map(fold_char) {
        if ch.is_alphanumeric() {
            current.push(ch);
        } else if !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn normalize_key(text: &str) -> String {
    normalize_tokens(text).concat()
}

// shortcut: covers common Latin accents only; full Unicode NFKD needs a crate.
fn fold_char(ch: char) -> char {
    match ch {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' | 'æ' => 'a',
        'ç' | 'ć' | 'č' | 'ĉ' | 'ċ' => 'c',
        'ď' | 'đ' => 'd',
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => 'e',
        'ğ' | 'ĝ' | 'ġ' | 'ģ' => 'g',
        'ĥ' | 'ħ' => 'h',
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => 'i',
        'ĵ' => 'j',
        'ķ' => 'k',
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => 'l',
        'ñ' | 'ń' | 'ņ' | 'ň' | 'ŉ' => 'n',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' | 'œ' => 'o',
        'ŕ' | 'ŗ' | 'ř' => 'r',
        'ś' | 'ŝ' | 'ş' | 'š' => 's',
        'ţ' | 'ť' | 'ŧ' => 't',
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => 'u',
        'ŵ' => 'w',
        'ý' | 'ÿ' | 'ŷ' => 'y',
        'ź' | 'ż' | 'ž' => 'z',
        'ß' => 's',
        _ => ch,
    }
}

fn compare_hits(a: &SearchHit, b: &SearchHit) -> Ordering {
    b.relevance
        .cmp(&a.relevance)
        .then_with(|| {
            normalize_key(a.item.title.as_deref().unwrap_or(""))
                .cmp(&normalize_key(b.item.title.as_deref().unwrap_or("")))
        })
        .then_with(|| {
            a.item
                .year
                .unwrap_or(u32::MAX)
                .cmp(&b.item.year.unwrap_or(u32::MAX))
        })
        .then_with(|| kind_order(a.item.kind).cmp(&kind_order(b.item.kind)))
        .then_with(|| season_order(a.item.season).cmp(&season_order(b.item.season)))
        .then_with(|| episode_order(a.item.episode).cmp(&episode_order(b.item.episode)))
        .then_with(|| {
            normalize_key(&a.item.path.to_string_lossy())
                .cmp(&normalize_key(&b.item.path.to_string_lossy()))
        })
}

fn compare_entries(a: &SearchEntry, b: &SearchEntry) -> Ordering {
    b.relevance()
        .cmp(&a.relevance())
        .then_with(|| normalize_key(a.title()).cmp(&normalize_key(b.title())))
        .then_with(|| a.year().cmp(&b.year()))
        .then_with(|| entry_kind_order(a).cmp(&entry_kind_order(b)))
        .then_with(|| a.sort_key().cmp(&b.sort_key()))
}

fn kind_order(kind: MediaKind) -> u8 {
    match kind {
        MediaKind::Movie => 0,
        MediaKind::Episode => 1,
        MediaKind::Other => 2,
    }
}

fn entry_kind_order(entry: &SearchEntry) -> u8 {
    match entry {
        SearchEntry::Series(_) => 0,
        SearchEntry::Item(hit) => kind_order(hit.item.kind),
    }
}

fn season_order(season: Option<u32>) -> u32 {
    season.unwrap_or(u32::MAX)
}

fn episode_order(episode: Option<u32>) -> u32 {
    episode.unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn movie(title: &str, year: Option<u32>, genres: &[&str]) -> SearchItem {
        SearchItem {
            path: PathBuf::from(format!("C:/lib/{}.mkv", title.replace(' ', "_"))),
            kind: MediaKind::Movie,
            title: Some(title.to_owned()),
            show_title: None,
            year,
            season: None,
            episode: None,
            genres: genres.iter().map(|genre| (*genre).to_owned()).collect(),
            watched: false,
            last_played: None,
        }
    }

    fn episode(show: &str, title: &str, season: u32, number: u32) -> SearchItem {
        SearchItem {
            path: PathBuf::from(format!("C:/lib/{show}/S{season:02}E{number:02}.mkv")),
            kind: MediaKind::Episode,
            title: Some(title.to_owned()),
            show_title: Some(show.to_owned()),
            year: None,
            season: Some(season),
            episode: Some(number),
            genres: Vec::new(),
            watched: false,
            last_played: None,
        }
    }

    fn titles(hits: &[SearchHit]) -> Vec<&str> {
        hits.iter()
            .map(|hit| hit.item.title.as_deref().unwrap_or(""))
            .collect()
    }

    #[test]
    fn tokens_match_case_punctuation_and_all_fields() {
        let items = vec![
            movie("The Matrix", Some(1999), &["Sci-Fi"]),
            movie("Amélie", Some(2001), &[]),
        ];

        let hits = search_flat(&items, &SearchQuery::new("the_matrix.1999!"));
        assert_eq!(titles(&hits), vec!["The Matrix"]);

        let hits = search_flat(&items, &SearchQuery::new("sci fi"));
        assert_eq!(titles(&hits), vec!["The Matrix"]);

        let hits = search_flat(&items, &SearchQuery::new("AMELIE"));
        assert_eq!(titles(&hits), vec!["Amélie"]);

        // Every query token must match somewhere.
        assert!(search_flat(&items, &SearchQuery::new("matrix 2001")).is_empty());
    }

    #[test]
    fn unicode_case_and_decomposed_accents_match() {
        let items = vec![
            movie("Café", None, &[]),
            movie("Über", None, &[]),
            movie("Москва", None, &[]),
        ];
        assert_eq!(
            titles(&search_flat(&items, &SearchQuery::new("cafe\u{301}"))),
            vec!["Café"]
        );
        assert_eq!(
            titles(&search_flat(&items, &SearchQuery::new("UBER"))),
            vec!["Über"]
        );
        assert_eq!(
            titles(&search_flat(&items, &SearchQuery::new("москва"))),
            vec!["Москва"]
        );
    }

    #[test]
    fn ranking_prefers_title_then_show_then_path() {
        let mut by_path = movie("Unrelated", None, &[]);
        by_path.path = PathBuf::from("C:/lib/Arrival.mkv");
        let items = vec![
            by_path,
            episode("Arrival", "Pilot", 1, 1),
            movie("Arrival", None, &[]),
        ];
        let hits = search_flat(&items, &SearchQuery::new("arrival"));
        assert_eq!(titles(&hits), vec!["Arrival", "Pilot", "Unrelated"]);
        assert!(hits[0].relevance > hits[1].relevance);
        assert!(hits[1].relevance > hits[2].relevance);
    }

    #[test]
    fn filters_and_year_range() {
        let mut watched = movie("Watched", Some(2010), &[]);
        watched.watched = true;
        let mut recent = movie("Recent", Some(2000), &[]);
        recent.last_played = Some(200);
        let mut old = movie("Old", Some(1990), &[]);
        old.last_played = Some(50);
        let items = vec![
            watched.clone(),
            recent.clone(),
            old.clone(),
            movie("Undated", None, &[]),
            episode("Show", "Ep", 1, 1),
        ];

        let mut query = SearchQuery::new("");
        query.filter = LibraryFilter::Movies;
        assert_eq!(
            titles(&search_flat(&items, &query)),
            vec!["Old", "Recent", "Undated", "Watched"]
        );

        query.filter = LibraryFilter::Episodes;
        assert_eq!(titles(&search_flat(&items, &query)), vec!["Ep"]);

        query.filter = LibraryFilter::Unwatched;
        assert_eq!(
            titles(&search_flat(&items, &query)),
            vec!["Ep", "Old", "Recent", "Undated"]
        );

        query.filter = LibraryFilter::Recent(100);
        assert_eq!(titles(&search_flat(&items, &query)), vec!["Recent"]);

        query.filter = LibraryFilter::All;
        query.year_from = Some(1999);
        query.year_to = Some(2010);
        assert_eq!(
            titles(&search_flat(&items, &query)),
            vec!["Recent", "Watched"]
        );
    }

    #[test]
    fn empty_query_keeps_every_matching_item_with_zero_relevance() {
        let items = vec![
            movie("Zeta", Some(2002), &[]),
            movie("Alpha", Some(1999), &[]),
            movie("Alpha", Some(2001), &[]),
        ];
        let hits = search_flat(&items, &SearchQuery::new(""));
        assert_eq!(titles(&hits), vec!["Alpha", "Alpha", "Zeta"]);
        assert!(hits.iter().all(|hit| hit.relevance == 0));
        assert_eq!(
            hits.iter().map(|hit| hit.item.year).collect::<Vec<_>>(),
            vec![Some(1999), Some(2001), Some(2002)]
        );
    }

    #[test]
    fn ordering_is_stable_regardless_of_input_order() {
        let a = movie("Same", None, &[]);
        let mut b = movie("Same", None, &[]);
        b.path = PathBuf::from("C:/lib/z.mkv");
        let mut c = movie("Same", None, &[]);
        c.path = PathBuf::from("C:/lib/middle.mkv");
        let query = SearchQuery::new("");
        let forward = search_flat(&[a.clone(), b.clone(), c.clone()], &query);
        let reverse = search_flat(&[c, b, a], &query);
        assert_eq!(forward, reverse);
        assert_eq!(
            forward
                .iter()
                .map(|hit| hit.item.path.clone())
                .collect::<Vec<_>>(),
            vec![
                PathBuf::from("C:/lib/middle.mkv"),
                PathBuf::from("C:/lib/Same.mkv"),
                PathBuf::from("C:/lib/z.mkv")
            ]
        );
    }

    #[test]
    fn grouped_results_form_series_seasons_and_keep_movies_flat() {
        let items = vec![
            movie("Arrival", Some(2016), &[]),
            episode("Severance", "Good News About Hell", 1, 1),
            episode("Severance", "Half Loop", 1, 2),
            episode("Severance", "In Perpetuity", 2, 1),
            episode("The Expanse", "Dulcinea", 1, 1),
            episode("No Show", "Orphan", 0, 0),
        ];
        let mut orphan = episode("No Show", "Orphan", 0, 0);
        orphan.show_title = None;
        let mut items = items;
        items.pop();
        items.push(orphan);

        let entries = search_grouped(&items, &SearchQuery::new(""));
        assert_eq!(entries.len(), 4);
        let entry_titles = entries.iter().map(SearchEntry::title).collect::<Vec<_>>();
        assert_eq!(
            entry_titles,
            vec!["Arrival", "Orphan", "Severance", "The Expanse"]
        );

        let SearchEntry::Series(severance) = &entries[2] else {
            panic!("expected a series");
        };
        assert_eq!(severance.show_title, "Severance");
        assert_eq!(severance.episode_count(), 3);
        assert_eq!(
            severance
                .seasons
                .iter()
                .map(|season| season.season)
                .collect::<Vec<_>>(),
            vec![Some(1), Some(2)]
        );
        assert_eq!(
            severance.seasons[0]
                .episodes
                .iter()
                .map(|hit| hit.item.episode)
                .collect::<Vec<_>>(),
            vec![Some(1), Some(2)]
        );

        let hits = search_flat(&items, &SearchQuery::new("severance"));
        assert_eq!(
            titles(&hits),
            vec!["Good News About Hell", "Half Loop", "In Perpetuity"]
        );
        let grouped = search_grouped(&items, &SearchQuery::new("severance"));
        assert_eq!(grouped.len(), 1);
        assert_eq!(grouped[0].relevance(), hits[0].relevance);
    }

    #[test]
    fn from_library_copies_metadata_without_touching_storage() {
        let item = LibraryItem {
            path: PathBuf::from("C:/lib/Arrival.mkv"),
            kind: MediaKind::Movie,
            metadata: crate::library::LocalMetadata {
                title: Some("Arrival".into()),
                year: Some(2016),
                genres: vec!["Drama".into()],
                ..Default::default()
            },
            metadata_issue: None,
            sidecars: Default::default(),
        };
        let search = SearchItem::from_library(&item, true, Some(42));
        assert_eq!(search.title.as_deref(), Some("Arrival"));
        assert_eq!(search.genres, vec!["Drama"]);
        assert!(search.watched);
        assert_eq!(search.last_played, Some(42));
    }
}

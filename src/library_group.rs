//! Group indexed library items into movies and series -> seasons -> episodes.
//!
//! Pure, in-memory and UI/DB-free: callers own scanning, playback and
//! persistence. Keys are built only from normalized titles, years and episode
//! numbers, so they survive renames and moves and can be used as database ids.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::path::Path;

use crate::library::{LibraryItem, LocalMetadata, MediaKind};

/// Placed in a key wherever a title, year, season or episode number is absent.
const UNKNOWN: &str = "?";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MovieGroup {
    pub key: String,
    pub title: String,
    pub year: Option<u32>,
    pub items: Vec<LibraryItem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpisodeGroup {
    pub key: String,
    pub number: Option<u32>,
    pub title: Option<String>,
    pub items: Vec<LibraryItem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeasonGroup {
    pub key: String,
    pub number: Option<u32>,
    pub episodes: Vec<EpisodeGroup>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeriesGroup {
    pub key: String,
    pub title: String,
    pub seasons: Vec<SeasonGroup>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GroupCounts {
    pub movies: usize,
    pub series: usize,
    pub seasons: usize,
    pub episodes: usize,
    pub other: usize,
    /// Total indexed files, including unclassified ones.
    pub files: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LibraryGroups {
    pub movies: Vec<MovieGroup>,
    pub series: Vec<SeriesGroup>,
    pub other: Vec<LibraryItem>,
}

impl LibraryGroups {
    pub fn counts(&self) -> GroupCounts {
        let seasons: Vec<_> = self
            .series
            .iter()
            .flat_map(|series| &series.seasons)
            .collect();
        let episodes: Vec<_> = seasons.iter().flat_map(|season| &season.episodes).collect();
        GroupCounts {
            movies: self.movies.len(),
            series: self.series.len(),
            seasons: seasons.len(),
            episodes: episodes.len(),
            other: self.other.len(),
            files: self
                .movies
                .iter()
                .map(|movie| movie.items.len())
                .sum::<usize>()
                + episodes
                    .iter()
                    .map(|episode| episode.items.len())
                    .sum::<usize>()
                + self.other.len(),
        }
    }
}

impl SeriesGroup {
    pub fn seasons(&self) -> &[SeasonGroup] {
        &self.seasons
    }
}

impl SeasonGroup {
    pub fn episodes(&self) -> &[EpisodeGroup] {
        &self.episodes
    }
}

/// Group items by local metadata. Items are moved into the returned groups;
/// ordering never depends on input order.
pub fn group_items<I>(items: I) -> LibraryGroups
where
    I: IntoIterator<Item = LibraryItem>,
{
    // Sorting first makes display titles and file order deterministic even
    // when a scan yields the same files in a different order.
    let mut items: Vec<_> = items.into_iter().collect();
    items.sort_by(|a, b| a.path.cmp(&b.path));

    let mut movies: BTreeMap<String, MovieGroup> = BTreeMap::new();
    let mut series: BTreeMap<String, SeriesAccum> = BTreeMap::new();
    let mut other = Vec::new();

    for item in items {
        match item.kind {
            MediaKind::Movie => {
                let title = display_title(item.metadata.title.as_deref(), &item.path);
                let normalized = normalize(&title);
                let year = item.metadata.year;
                let key = movie_key(&normalized, year);
                movies
                    .entry(key.clone())
                    .or_insert_with(|| MovieGroup {
                        key,
                        title,
                        year,
                        items: Vec::new(),
                    })
                    .items
                    .push(item);
            }
            MediaKind::Episode => {
                let show = show_title(&item.metadata, &item.path);
                let show_key = normalize(&show);
                let series_key = series_key(&show_key);
                let season = item.metadata.season;
                let season_key = season_key(&show_key, season);
                let episode_key = episode_key(
                    &show_key,
                    season,
                    item.metadata.episode,
                    &normalize(&display_title(item.metadata.title.as_deref(), &item.path)),
                );
                let series = series
                    .entry(series_key.clone())
                    .or_insert_with(|| SeriesAccum {
                        key: series_key,
                        title: show,
                        seasons: BTreeMap::new(),
                    });
                let season =
                    series
                        .seasons
                        .entry(season_key.clone())
                        .or_insert_with(|| SeasonAccum {
                            key: season_key,
                            number: season,
                            episodes: BTreeMap::new(),
                        });
                season
                    .episodes
                    .entry(episode_key.clone())
                    .or_insert_with(|| EpisodeGroup {
                        key: episode_key,
                        number: item.metadata.episode,
                        title: non_empty(item.metadata.title.as_deref()),
                        items: Vec::new(),
                    })
                    .items
                    .push(item);
            }
            MediaKind::Other => other.push(item),
        }
    }

    let series = series
        .into_values()
        .map(
            |SeriesAccum {
                 key,
                 title,
                 seasons,
             }| {
                let seasons = seasons
                    .into_values()
                    .map(
                        |SeasonAccum {
                             key,
                             number,
                             episodes,
                         }| {
                            let mut episodes: Vec<_> = episodes.into_values().collect();
                            episodes.sort_by(|a, b| {
                                missing_last(a.number, b.number)
                                    .then_with(|| a.number.cmp(&b.number))
                                    .then_with(|| a.key.cmp(&b.key))
                            });
                            SeasonGroup {
                                key,
                                number,
                                episodes,
                            }
                        },
                    )
                    .collect();
                SeriesGroup {
                    key,
                    title,
                    seasons,
                }
            },
        )
        .collect();

    LibraryGroups {
        movies: movies.into_values().collect(),
        series,
        other,
    }
}

#[derive(Default)]
struct SeriesAccum {
    key: String,
    title: String,
    seasons: BTreeMap<String, SeasonAccum>,
}

#[derive(Default)]
struct SeasonAccum {
    key: String,
    number: Option<u32>,
    episodes: BTreeMap<String, EpisodeGroup>,
}

/// `None` sorts after any present number, then numbers ascending.
fn missing_last(a: Option<u32>, b: Option<u32>) -> Ordering {
    a.is_none().cmp(&b.is_none())
}

fn normalize(value: &str) -> String {
    let normalized: String = value
        .to_lowercase()
        .chars()
        .map(|ch| if ch.is_alphanumeric() { ch } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if normalized.is_empty() {
        UNKNOWN.to_owned()
    } else {
        normalized
    }
}

fn display_title(value: Option<&str>, path: &Path) -> String {
    non_empty(value).unwrap_or_else(|| {
        path.file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .filter(|stem| !stem.trim().is_empty())
            .unwrap_or_else(|| "Unknown".to_owned())
    })
}

fn non_empty(value: Option<&str>) -> Option<String> {
    value
        .filter(|value| !value.trim().is_empty())
        .map(|value| value.trim().to_owned())
}

/// Missing show titles fall back to the item title, then the file stem.
fn show_title(metadata: &LocalMetadata, path: &Path) -> String {
    display_title(
        metadata.show_title.as_deref().or(metadata.title.as_deref()),
        path,
    )
}

fn number_key(value: Option<u32>) -> String {
    value
        .map(|value| value.to_string())
        .unwrap_or_else(|| UNKNOWN.to_owned())
}

fn movie_key(normalized: &str, year: Option<u32>) -> String {
    format!("movie:{normalized}:{}", number_key(year))
}

fn series_key(normalized: &str) -> String {
    format!("series:{normalized}")
}

fn season_key(normalized: &str, season: Option<u32>) -> String {
    format!("season:{normalized}:{}", number_key(season))
}

// The title disambiguates duplicate numbers; adding a title to metadata later
// therefore gives that episode a new key.
fn episode_key(normalized: &str, season: Option<u32>, episode: Option<u32>, title: &str) -> String {
    format!(
        "episode:{normalized}:{}:{}:{title}",
        number_key(season),
        number_key(episode)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn item(
        path: &str,
        kind: MediaKind,
        title: Option<&str>,
        show: Option<&str>,
        year: Option<u32>,
        season: Option<u32>,
        episode: Option<u32>,
    ) -> LibraryItem {
        LibraryItem {
            path: PathBuf::from(path),
            kind,
            metadata: LocalMetadata {
                title: title.map(str::to_owned),
                show_title: show.map(str::to_owned),
                year,
                season,
                episode,
                ..Default::default()
            },
            metadata_issue: None,
            sidecars: Default::default(),
        }
    }

    fn episode(
        path: &str,
        show: &str,
        season: Option<u32>,
        number: Option<u32>,
        title: &str,
    ) -> LibraryItem {
        item(
            path,
            MediaKind::Episode,
            Some(title),
            Some(show),
            None,
            season,
            number,
        )
    }

    #[test]
    fn groups_movies_series_seasons_and_episodes() {
        let groups = group_items([
            item(
                "C:/lib/Movies/Arrival (2016).mkv",
                MediaKind::Movie,
                Some("Arrival"),
                None,
                Some(2016),
                None,
                None,
            ),
            episode(
                "C:/lib/TV/Severance/S01E01.mkv",
                "Severance",
                Some(1),
                Some(1),
                "Good News About Hell",
            ),
            episode(
                "C:/lib/TV/Severance/S02E01.mkv",
                "Severance",
                Some(2),
                Some(1),
                "Who Is Alive?",
            ),
            episode(
                "C:/lib/TV/Severance/S02E02.mkv",
                "Severance",
                Some(2),
                Some(2),
                "Half Loop",
            ),
        ]);

        assert_eq!(
            groups.counts(),
            GroupCounts {
                movies: 1,
                series: 1,
                seasons: 2,
                episodes: 3,
                other: 0,
                files: 4,
            }
        );
        assert_eq!(groups.movies[0].key, "movie:arrival:2016");
        assert_eq!(groups.movies[0].title, "Arrival");
        let series = &groups.series[0];
        assert_eq!(series.key, "series:severance");
        assert_eq!(series.title, "Severance");
        let numbers: Vec<_> = series
            .seasons()
            .iter()
            .map(|season| season.number)
            .collect();
        assert_eq!(numbers, vec![Some(1), Some(2)]);
        assert_eq!(series.seasons[0].key, "season:severance:1");
        assert_eq!(
            series.seasons[0].episodes[0].key,
            "episode:severance:1:1:good news about hell"
        );
        assert_eq!(
            series.seasons[1].episodes[0].title.as_deref(),
            Some("Who Is Alive?")
        );
    }

    #[test]
    fn normalizes_show_titles_but_keeps_a_display_title() {
        let groups = group_items([
            episode("b.mkv", "the show!", Some(1), Some(2), "B"),
            episode("a.mkv", "THE SHOW", Some(1), Some(1), "A"),
            episode("c.mkv", "The-Show", Some(1), Some(3), "C"),
        ]);

        assert_eq!(groups.series.len(), 1);
        assert_eq!(groups.series[0].key, "series:the show");
        // The display title comes from the first file by path, not the normalized key.
        assert_eq!(groups.series[0].title, "THE SHOW");
        assert_eq!(groups.series[0].seasons[0].episodes.len(), 3);
        assert!(groups.series[0].seasons[0]
            .episodes
            .iter()
            .all(|episode| episode.key.starts_with("episode:the show:1:")));
    }

    #[test]
    fn groups_episodes_with_missing_season_or_episode() {
        let groups = group_items([
            episode("a.mkv", "Show", Some(2), Some(1), "Known"),
            episode("b.mkv", "Show", None, Some(4), "No season"),
            episode("c.mkv", "Show", Some(1), None, "No number"),
            episode("d.mkv", "Show", None, None, "Neither"),
        ]);

        let seasons = &groups.series[0].seasons;
        assert_eq!(seasons.len(), 3);
        assert_eq!(seasons[0].number, Some(1));
        assert_eq!(seasons[1].number, Some(2));
        assert_eq!(seasons[2].number, None);
        assert_eq!(seasons[2].key, "season:show:?");
        let last = seasons.last().unwrap();
        assert_eq!(last.episodes[0].key, "episode:show:?:4:no season");
        assert_eq!(last.episodes[1].key, "episode:show:?:?:neither");
        assert_eq!(seasons[0].episodes[0].key, "episode:show:1:?:no number");
    }

    #[test]
    fn keeps_duplicate_episode_numbers_as_distinct_groups() {
        let groups = group_items([
            episode("b.mkv", "Show", Some(1), Some(2), "The Sequel"),
            episode("a.mkv", "Show", Some(1), Some(2), "Pilot"),
            episode("c.mkv", "Show", Some(1), Some(2), "Pilot"),
        ]);

        let episodes = &groups.series[0].seasons[0].episodes;
        assert_eq!(episodes.len(), 2);
        assert!(episodes.iter().all(|entry| entry.number == Some(2)));
        assert_eq!(episodes[0].title.as_deref(), Some("Pilot"));
        assert_eq!(episodes[0].items.len(), 2);
        assert_eq!(episodes[1].title.as_deref(), Some("The Sequel"));
    }

    #[test]
    fn groups_multiple_files_for_one_episode() {
        let groups = group_items([
            episode("c.mkv", "Show", Some(3), Some(7), "Finale"),
            episode("a.mkv", "Show", Some(3), Some(7), "Finale"),
            episode("b.mkv", "Show", Some(3), Some(7), "Finale"),
        ]);

        let episodes = &groups.series[0].seasons[0].episodes;
        assert_eq!(episodes.len(), 1);
        let paths: Vec<_> = episodes[0]
            .items
            .iter()
            .map(|item| item.path.to_string_lossy().into_owned())
            .collect();
        assert_eq!(paths, vec!["a.mkv", "b.mkv", "c.mkv"]);
        assert_eq!(groups.counts().files, 3);
        assert_eq!(groups.counts().episodes, 1);
    }

    #[test]
    fn groups_movies_with_the_same_title_and_year_and_splits_other_years() {
        let groups = group_items([
            item(
                "b.mkv",
                MediaKind::Movie,
                Some("Arrival"),
                None,
                Some(2016),
                None,
                None,
            ),
            item(
                "a.mkv",
                MediaKind::Movie,
                Some("ARRIVAL!"),
                None,
                Some(2016),
                None,
                None,
            ),
            item(
                "c.mkv",
                MediaKind::Movie,
                Some("Arrival"),
                None,
                Some(2017),
                None,
                None,
            ),
            item(
                "d.mkv",
                MediaKind::Movie,
                Some("Arrival"),
                None,
                None,
                None,
                None,
            ),
        ]);

        assert_eq!(groups.movies.len(), 3);
        assert_eq!(groups.movies[0].key, "movie:arrival:2016");
        assert_eq!(groups.movies[0].title, "ARRIVAL!");
        assert_eq!(groups.movies[0].items.len(), 2);
        assert_eq!(groups.movies[1].key, "movie:arrival:2017");
        assert_eq!(groups.movies[2].key, "movie:arrival:?");
    }

    #[test]
    fn grouping_is_deterministic_regardless_of_input_order() {
        let items = vec![
            episode("TV/Show z/S01E02.mkv", "Show Z", Some(1), Some(2), "Two"),
            episode("TV/Show a/S02E10.mkv", "Show A", Some(2), Some(10), "Ten"),
            episode("TV/Show a/S02E02.mkv", "Show A", Some(2), Some(2), "Two"),
            episode("TV/Show a/S01E01.mkv", "Show A", Some(1), Some(1), "One"),
            item(
                "Movies/Z.mkv",
                MediaKind::Movie,
                Some("Z"),
                None,
                Some(2001),
                None,
                None,
            ),
            item(
                "Movies/A.mkv",
                MediaKind::Movie,
                Some("A"),
                None,
                Some(1999),
                None,
                None,
            ),
            item(
                "Other/clip.mkv",
                MediaKind::Other,
                None,
                None,
                None,
                None,
                None,
            ),
        ];

        let forward = group_items(items.iter().cloned());
        let reversed = group_items(items.into_iter().rev());
        assert_eq!(forward, reversed);

        let titles: Vec<_> = forward
            .series
            .iter()
            .map(|series| series.title.as_str())
            .collect();
        assert_eq!(titles, vec!["Show A", "Show Z"]);
        let numbers: Vec<_> = forward.series[0].seasons[0]
            .episodes
            .iter()
            .map(|episode| episode.number)
            .collect();
        assert_eq!(numbers, vec![Some(1)]);
        let season_numbers: Vec<_> = forward.series[0]
            .seasons()
            .iter()
            .map(|season| season.number)
            .collect();
        assert_eq!(season_numbers, vec![Some(1), Some(2)]);
        let episode_numbers: Vec<_> = forward.series[0].seasons[1]
            .episodes()
            .iter()
            .map(|episode| episode.number)
            .collect();
        assert_eq!(episode_numbers, vec![Some(2), Some(10)]);
    }

    #[test]
    fn missing_show_title_falls_back_to_item_title_then_filename() {
        let groups = group_items([
            item(
                "b.mkv",
                MediaKind::Episode,
                Some("Pilot"),
                None,
                None,
                Some(1),
                Some(1),
            ),
            item("a.mkv", MediaKind::Episode, None, None, None, Some(1), None),
        ]);

        assert_eq!(groups.series.len(), 2);
        assert_eq!(groups.series[0].title, "a");
        assert_eq!(groups.series[0].key, "series:a");
        assert_eq!(groups.series[1].title, "Pilot");
    }

    #[test]
    fn other_items_are_collected_sorted_and_counted() {
        let groups = group_items([
            item("b.mkv", MediaKind::Other, None, None, None, None, None),
            item("a.mkv", MediaKind::Other, None, None, None, None, None),
        ]);

        assert_eq!(groups.movies.len(), 0);
        assert_eq!(groups.series.len(), 0);
        assert_eq!(groups.other.len(), 2);
        assert_eq!(
            groups.counts(),
            GroupCounts {
                other: 2,
                files: 2,
                ..Default::default()
            }
        );
        assert_eq!(groups.other[0].path, PathBuf::from("a.mkv"));
    }
}

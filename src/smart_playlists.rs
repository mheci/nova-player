//! Pure smart-playlist model: definitions, evaluation, sorting and JSON import/export.
//!
//! Works only on [`SmartItem`] values supplied by the caller. There is no GPUI,
//! database, filesystem or clock access here: watch state, ratings and added
//! dates arrive in [`WatchMetadata`]. Rules are bounded, and missing fields
//! never satisfy a rule (including `ne`), so `all`/`any` stay deterministic.
//!
//! Text comparisons fold case and common Latin diacritics; numeric values are
//! plain numbers; date values accept Unix seconds or `YYYY-MM-DD` (optionally
//! with a time). `runtime` values are seconds. `between` uses `low..high`
//! (inclusive) and `in` uses comma-separated values.

use std::cmp::Ordering;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::library::{LibraryItem, MediaKind};

/// JSON schema version. Anything else is rejected on import.
pub const PLAYLIST_VERSION: u32 = 1;
/// Hard cap on rules in one playlist.
pub const MAX_RULES: usize = 16;
/// Hard cap on results returned by [`evaluate`].
pub const MAX_RESULTS: usize = 1000;
pub const MAX_NAME_BYTES: usize = 256;
pub const MAX_VALUE_BYTES: usize = 1024;
pub const MAX_JSON_BYTES: usize = 64 * 1024;

const LCG_MUL: u64 = 6_364_136_223_846_793_005;
const LCG_ADD: u64 = 1_442_695_040_888_963_407;

/// Watch/provider state supplied by the caller for one item.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct WatchMetadata {
    pub watched: bool,
    /// Unix seconds.
    pub last_played: Option<i64>,
    pub rating: Option<f64>,
    /// Unix seconds.
    pub date_added: Option<i64>,
}

/// One media item with its watch metadata already attached.
#[derive(Debug, Clone, PartialEq)]
pub struct SmartItem {
    pub path: PathBuf,
    pub kind: MediaKind,
    pub title: Option<String>,
    pub year: Option<u32>,
    pub genres: Vec<String>,
    pub runtime_secs: Option<u64>,
    pub rating: Option<f64>,
    pub watched: bool,
    pub last_played: Option<i64>,
    pub date_added: Option<i64>,
}

impl SmartItem {
    /// Build from a library item without touching storage; watch fields come
    /// from the caller so this module stays independent of the database.
    pub fn from_library(item: &LibraryItem, watch: WatchMetadata) -> Self {
        Self {
            path: item.path.clone(),
            kind: item.kind,
            title: item.metadata.title.clone(),
            year: item.metadata.year,
            genres: item.metadata.genres.clone(),
            runtime_secs: item.metadata.runtime_secs,
            rating: watch.rating,
            watched: watch.watched,
            last_played: watch.last_played,
            date_added: watch.date_added,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MatchMode {
    #[default]
    All,
    Any,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Field {
    Title,
    Year,
    Genre,
    Kind,
    Runtime,
    Rating,
    Watched,
    LastPlayed,
    DateAdded,
    Path,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Operator {
    Eq,
    Ne,
    Contains,
    Starts,
    Gt,
    Lt,
    Between,
    In,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    pub field: Field,
    pub operator: Operator,
    pub value: String,
}

impl Rule {
    pub fn new(field: Field, operator: Operator, value: impl Into<String>) -> Self {
        Self {
            field,
            operator,
            value: value.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SortField {
    #[default]
    Title,
    Year,
    Added,
    LastPlayed,
    Runtime,
    Rating,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SmartPlaylist {
    pub name: String,
    pub match_mode: MatchMode,
    pub rules: Vec<Rule>,
    pub sort: SortField,
    /// `true` means descending; missing fields sort last either way.
    pub descending: bool,
    /// `Some` means seeded shuffle instead of field sorting.
    pub shuffle_seed: Option<u64>,
    pub limit: usize,
}

impl Default for SmartPlaylist {
    fn default() -> Self {
        Self {
            name: "Untitled".into(),
            match_mode: MatchMode::All,
            rules: Vec::new(),
            sort: SortField::Title,
            descending: false,
            shuffle_seed: None,
            limit: MAX_RESULTS,
        }
    }
}

impl SmartPlaylist {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Default::default()
        }
    }
}

/// Per-rule preview: how many supplied items satisfy that rule alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleExplanation {
    pub rule: Rule,
    pub description: String,
    pub matched: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preview {
    pub total: usize,
    /// Items satisfying the playlist's `all`/`any` rules.
    pub matched: usize,
    /// Items actually returned after sorting, shuffle and limit.
    pub returned: usize,
    pub per_rule: Vec<RuleExplanation>,
}

fn is_text_field(field: Field) -> bool {
    matches!(
        field,
        Field::Title | Field::Genre | Field::Kind | Field::Path
    )
}

fn field_name(field: Field) -> &'static str {
    match field {
        Field::Title => "title",
        Field::Year => "year",
        Field::Genre => "genre",
        Field::Kind => "kind",
        Field::Runtime => "runtime",
        Field::Rating => "rating",
        Field::Watched => "watched",
        Field::LastPlayed => "last played",
        Field::DateAdded => "date added",
        Field::Path => "path",
    }
}

fn sort_name(field: SortField) -> &'static str {
    match field {
        SortField::Title => "title",
        SortField::Year => "year",
        SortField::Added => "added",
        SortField::LastPlayed => "last played",
        SortField::Runtime => "runtime",
        SortField::Rating => "rating",
    }
}

/// Validate a definition before evaluation or import. Values are checked
/// against their field's type, so a bad rule fails early with a clear message.
pub fn validate(playlist: &SmartPlaylist) -> Result<(), String> {
    if playlist.name.trim().is_empty() || playlist.name.chars().any(char::is_control) {
        return Err("playlist name is empty or contains a control character".into());
    }
    if playlist.name.len() > MAX_NAME_BYTES {
        return Err(format!(
            "playlist name is {} bytes (limit {MAX_NAME_BYTES})",
            playlist.name.len()
        ));
    }
    if playlist.rules.len() > MAX_RULES {
        return Err(format!(
            "playlist has {} rules (limit {MAX_RULES})",
            playlist.rules.len()
        ));
    }
    if !(1..=MAX_RESULTS).contains(&playlist.limit) {
        return Err(format!(
            "playlist limit {} is outside 1..={MAX_RESULTS}",
            playlist.limit
        ));
    }
    for (index, rule) in playlist.rules.iter().enumerate() {
        validate_rule(index, rule)?;
    }
    Ok(())
}

fn validate_rule(index: usize, rule: &Rule) -> Result<(), String> {
    let fail = |message: &str| -> String { format!("rule {index}: {message}") };
    if rule.value.is_empty() || rule.value.len() > MAX_VALUE_BYTES {
        return Err(fail(&format!(
            "value is empty or longer than {MAX_VALUE_BYTES} bytes"
        )));
    }
    if rule.value.chars().any(char::is_control) {
        return Err(fail("value contains a control character"));
    }

    match rule.field {
        Field::Watched => {
            if !matches!(rule.operator, Operator::Eq | Operator::Ne) {
                return Err(fail("watched only supports eq/ne"));
            }
            parse_bool(&rule.value).ok_or_else(|| fail("watched value is not true/false"))?;
        }
        field if is_text_field(field) => {
            if !matches!(
                rule.operator,
                Operator::Eq | Operator::Ne | Operator::Contains | Operator::Starts | Operator::In
            ) {
                return Err(fail(&format!(
                    "{} only supports eq/ne/contains/starts/in",
                    field_name(field)
                )));
            }
            if normalize_text(&rule.value).is_empty() {
                return Err(fail("value has no searchable characters"));
            }
            if field == Field::Kind
                && matches!(rule.operator, Operator::Eq | Operator::Ne | Operator::In)
            {
                for value in split_values(&rule.value) {
                    if !known_kind(value) {
                        return Err(fail(&format!("unknown kind \"{value}\"")));
                    }
                }
            }
        }
        field => {
            if matches!(rule.operator, Operator::Contains | Operator::Starts) {
                return Err(fail(&format!(
                    "{} only supports eq/ne/gt/lt/between/in",
                    field_name(field)
                )));
            }
            if matches!(rule.operator, Operator::Between) {
                let (low, high) = parse_range(field, &rule.value)
                    .ok_or_else(|| fail("between expects two valid values as low..high"))?;
                if low > high {
                    return Err(fail("between lower bound is above its upper bound"));
                }
                return Ok(());
            }
            for value in split_values(&rule.value) {
                let parsed = parse_value(field, value).ok_or_else(|| {
                    fail(&format!("\"{value}\" is not a valid {}", field_name(field)))
                })?;
                if matches!(field, Field::Year | Field::Runtime) && parsed < 0.0 {
                    return Err(fail(&format!("{} cannot be negative", field_name(field))));
                }
            }
        }
    }
    Ok(())
}

/// Match all supplied rules (`all`) or at least one (`any`). An empty rule
/// list matches every item.
pub fn evaluate(items: &[SmartItem], playlist: &SmartPlaylist) -> Result<Vec<SmartItem>, String> {
    validate(playlist)?;
    let matched = selected(items, playlist);
    Ok(sorted(matched, playlist))
}

/// Counts for a preview without cloning the resulting items.
pub fn preview(items: &[SmartItem], playlist: &SmartPlaylist) -> Result<Preview, String> {
    validate(playlist)?;
    let per_rule = playlist
        .rules
        .iter()
        .map(|rule| RuleExplanation {
            rule: rule.clone(),
            description: describe_rule(rule),
            matched: items.iter().filter(|item| matches(item, rule)).count(),
        })
        .collect();
    let matched = selected(items, playlist).len();
    Ok(Preview {
        total: items.len(),
        matched,
        returned: matched.min(playlist.limit),
        per_rule,
    })
}

fn selected<'a>(items: &'a [SmartItem], playlist: &SmartPlaylist) -> Vec<&'a SmartItem> {
    items
        .iter()
        .filter(|item| {
            if playlist.rules.is_empty() {
                return true;
            }
            if playlist.match_mode == MatchMode::All {
                playlist.rules.iter().all(|rule| matches(item, rule))
            } else {
                playlist.rules.iter().any(|rule| matches(item, rule))
            }
        })
        .collect()
}

fn matches(item: &SmartItem, rule: &Rule) -> bool {
    match rule.field {
        Field::Title => text_match(item.title.as_deref(), rule),
        Field::Genre => item
            .genres
            .iter()
            .any(|genre| text_match(Some(genre), rule)),
        Field::Kind => text_match(Some(kind_value(item.kind)), rule),
        Field::Path => text_match(Some(&item.path.to_string_lossy()), rule),
        Field::Year => number_match(item.year.map(f64::from), rule.field, rule),
        Field::Runtime => number_match(item.runtime_secs.map(|secs| secs as f64), rule.field, rule),
        Field::Rating => number_match(
            item.rating.filter(|rating| rating.is_finite()),
            rule.field,
            rule,
        ),
        Field::Watched => match (parse_bool(&rule.value), rule.operator) {
            (Some(expected), Operator::Eq) => item.watched == expected,
            (Some(expected), Operator::Ne) => item.watched != expected,
            _ => false,
        },
        Field::LastPlayed => {
            number_match(item.last_played.map(|value| value as f64), rule.field, rule)
        }
        Field::DateAdded => {
            number_match(item.date_added.map(|value| value as f64), rule.field, rule)
        }
    }
}

fn text_match(actual: Option<&str>, rule: &Rule) -> bool {
    let Some(actual) = actual else {
        return false;
    };
    let actual = normalize_text(actual);
    match rule.operator {
        Operator::Eq => actual == normalize_text(&rule.value),
        Operator::Ne => actual != normalize_text(&rule.value),
        Operator::Contains => actual.contains(&normalize_text(&rule.value)),
        Operator::Starts => actual.starts_with(&normalize_text(&rule.value)),
        Operator::In => split_values(&rule.value).any(|value| actual == normalize_text(value)),
        _ => false,
    }
}

fn number_match(actual: Option<f64>, field: Field, rule: &Rule) -> bool {
    let Some(actual) = actual else {
        return false;
    };
    match rule.operator {
        Operator::Between => parse_range(field, &rule.value)
            .is_some_and(|(low, high)| actual >= low && actual <= high),
        Operator::In => split_values(&rule.value)
            .filter_map(|value| parse_value(field, value))
            .any(|expected| actual == expected),
        _ => parse_value(field, &rule.value).is_some_and(|expected| match rule.operator {
            Operator::Eq => actual == expected,
            Operator::Ne => actual != expected,
            Operator::Gt => actual > expected,
            Operator::Lt => actual < expected,
            _ => false,
        }),
    }
}

fn kind_value(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Movie => "movie",
        MediaKind::Episode => "episode",
        MediaKind::Other => "other",
    }
}

fn known_kind(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "movie" | "episode" | "other"
    )
}

/// Case-fold, strip common Latin accents and drop punctuation/whitespace
/// boundaries, reusing the library search normalizer.
fn normalize_text(text: &str) -> String {
    crate::library_search::normalize_tokens(text).join(" ")
}

fn split_values(value: &str) -> impl Iterator<Item = &str> {
    value
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Some(true),
        "false" | "0" | "no" => Some(false),
        _ => None,
    }
}

fn parse_value(field: Field, text: &str) -> Option<f64> {
    let text = text.trim();
    let value = match field {
        Field::LastPlayed | Field::DateAdded => parse_timestamp(text)? as f64,
        _ => text.parse::<f64>().ok()?,
    };
    value.is_finite().then_some(value)
}

fn parse_range(field: Field, value: &str) -> Option<(f64, f64)> {
    let (low, high) = value.split_once("..")?;
    Some((parse_value(field, low)?, parse_value(field, high)?))
}

/// Unix seconds or `YYYY-MM-DD[T HH:MM[:SS]][Z]`.
fn parse_timestamp(text: &str) -> Option<i64> {
    let text = text.trim();
    if let Ok(seconds) = text.parse::<i64>() {
        return Some(seconds);
    }
    let date = text.get(..10)?;
    if date.as_bytes()[4] != b'-' || date.as_bytes()[7] != b'-' {
        return None;
    }
    let year: i64 = date.get(..4)?.parse().ok()?;
    let month: i64 = date.get(5..7)?.parse().ok()?;
    let day: i64 = date.get(8..10)?.parse().ok()?;
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }
    let mut seconds = days_from_civil(year, month, day) * 86_400;
    let rest = &text[10..];
    if !rest.is_empty() {
        let rest = rest.strip_prefix('T').or_else(|| rest.strip_prefix(' '))?;
        let rest = rest.strip_suffix('Z').unwrap_or(rest);
        let (hour, minute, second) = match rest.len() {
            5 => (rest.get(..2)?, rest.get(3..5)?, "00"),
            8 => (rest.get(..2)?, rest.get(3..5)?, rest.get(6..8)?),
            _ => return None,
        };
        if rest.as_bytes()[2] != b':' || (rest.len() == 8 && rest.as_bytes()[5] != b':') {
            return None;
        }
        let hour: i64 = hour.parse().ok()?;
        let minute: i64 = minute.parse().ok()?;
        let second: i64 = second.parse().ok()?;
        if hour > 23 || minute > 59 || second > 59 {
            return None;
        }
        seconds += hour * 3600 + minute * 60 + second;
    }
    Some(seconds)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => 0,
    }
}

// Days since 1970-01-01; no date crate needed for the supported range.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let shifted_month = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn sorted(matched: Vec<&SmartItem>, playlist: &SmartPlaylist) -> Vec<SmartItem> {
    let mut ordered = matched;
    if let Some(seed) = playlist.shuffle_seed {
        // Sort first so a seed always permutes the same base order.
        ordered.sort_by(|a, b| a.path.cmp(&b.path));
        let mut state = seed;
        for i in (1..ordered.len()).rev() {
            state = state.wrapping_mul(LCG_MUL).wrapping_add(LCG_ADD);
            let j = (state >> 33) as usize % (i + 1);
            ordered.swap(i, j);
        }
    } else {
        ordered.sort_by(|a, b| sort_cmp(a, b, playlist));
    }
    ordered.into_iter().take(playlist.limit).cloned().collect()
}

fn sort_cmp(a: &SmartItem, b: &SmartItem, playlist: &SmartPlaylist) -> Ordering {
    let primary = match playlist.sort {
        SortField::Title => {
            cmp_opt_str(a.title.as_deref(), b.title.as_deref(), playlist.descending)
        }
        SortField::Year => cmp_opt(a.year, b.year, playlist.descending),
        SortField::Added => cmp_opt(a.date_added, b.date_added, playlist.descending),
        SortField::LastPlayed => cmp_opt(a.last_played, b.last_played, playlist.descending),
        SortField::Runtime => cmp_opt(a.runtime_secs, b.runtime_secs, playlist.descending),
        SortField::Rating => cmp_opt_f64(a.rating, b.rating, playlist.descending),
    };
    primary.then_with(|| a.path.cmp(&b.path))
}

fn cmp_opt<T: Ord>(a: Option<T>, b: Option<T>, descending: bool) -> Ordering {
    match (a, b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(a), Some(b)) => {
            let order = a.cmp(&b);
            if descending {
                order.reverse()
            } else {
                order
            }
        }
    }
}

fn cmp_opt_f64(a: Option<f64>, b: Option<f64>, descending: bool) -> Ordering {
    match (a, b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(a), Some(b)) => {
            let order = a.total_cmp(&b);
            if descending {
                order.reverse()
            } else {
                order
            }
        }
    }
}

fn cmp_opt_str(a: Option<&str>, b: Option<&str>, descending: bool) -> Ordering {
    match (a, b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(a), Some(b)) => {
            let order = normalize_text(a).cmp(&normalize_text(b));
            if descending {
                order.reverse()
            } else {
                order
            }
        }
    }
}

/// Human-readable text for one rule, suitable for a preview row.
pub fn describe_rule(rule: &Rule) -> String {
    let field = field_name(rule.field);
    match rule.operator {
        Operator::Eq => format!("{field} is \"{}\"", rule.value),
        Operator::Ne => format!("{field} is not \"{}\"", rule.value),
        Operator::Contains => format!("{field} contains \"{}\"", rule.value),
        Operator::Starts => format!("{field} starts with \"{}\"", rule.value),
        Operator::Gt => format!("{field} > {}", rule.value),
        Operator::Lt => format!("{field} < {}", rule.value),
        Operator::Between => format!("{field} between {}", rule.value.replace("..", " and ")),
        Operator::In => format!("{field} in [{}]", rule.value),
    }
}

/// Short human-readable summary of a whole definition.
pub fn summarize(playlist: &SmartPlaylist) -> String {
    let rules = if playlist.rules.is_empty() {
        "all items".to_owned()
    } else {
        let joiner = if playlist.match_mode == MatchMode::All {
            " and "
        } else {
            " or "
        };
        playlist
            .rules
            .iter()
            .map(describe_rule)
            .collect::<Vec<_>>()
            .join(joiner)
    };
    let order = match playlist.shuffle_seed {
        Some(seed) => format!("shuffled (seed {seed})"),
        None => format!(
            "sorted by {} {}",
            sort_name(playlist.sort),
            if playlist.descending { "desc" } else { "asc" }
        ),
    };
    format!(
        "\"{}\": {rules}; {order}; limit {}",
        playlist.name, playlist.limit
    )
}

#[derive(Serialize, Deserialize)]
struct PlaylistFile {
    version: u32,
    #[serde(flatten)]
    playlist: SmartPlaylist,
}

/// Serialize a validated definition as versioned JSON.
pub fn export_json(playlist: &SmartPlaylist) -> Result<String, String> {
    validate(playlist)?;
    let file = PlaylistFile {
        version: PLAYLIST_VERSION,
        playlist: playlist.clone(),
    };
    serde_json::to_string_pretty(&file).map_err(|error| format!("serialize playlist: {error}"))
}

/// Parse a versioned definition, rejecting unsupported versions, malformed
/// JSON and invalid rules.
pub fn import_json(text: &str) -> Result<SmartPlaylist, String> {
    if text.len() > MAX_JSON_BYTES {
        return Err(format!(
            "playlist JSON is larger than {MAX_JSON_BYTES} bytes"
        ));
    }
    let file: PlaylistFile =
        serde_json::from_str(text).map_err(|error| format!("invalid playlist JSON: {error}"))?;
    if file.version != PLAYLIST_VERSION {
        return Err(format!(
            "unsupported playlist version {} (expected {PLAYLIST_VERSION})",
            file.version
        ));
    }
    validate(&file.playlist)?;
    Ok(file.playlist)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::LocalMetadata;

    fn item(name: &str, title: Option<&str>) -> SmartItem {
        SmartItem {
            path: PathBuf::from(format!("C:/lib/{name}")),
            kind: MediaKind::Movie,
            title: title.map(str::to_owned),
            year: None,
            genres: Vec::new(),
            runtime_secs: None,
            rating: None,
            watched: false,
            last_played: None,
            date_added: None,
        }
    }

    fn playlist(rules: Vec<Rule>) -> SmartPlaylist {
        SmartPlaylist {
            name: "Test".into(),
            rules,
            ..Default::default()
        }
    }

    // Owned titles so assertions can compare against string literals without
    // borrowing from a temporary result.
    #[derive(Debug)]
    struct Titles(Vec<String>);

    impl PartialEq<Vec<&str>> for Titles {
        fn eq(&self, other: &Vec<&str>) -> bool {
            self.0 == *other
        }
    }

    fn titles(items: &[SmartItem]) -> Titles {
        Titles(
            items
                .iter()
                .map(|item| item.title.as_deref().unwrap_or("").to_owned())
                .collect(),
        )
    }

    fn rules(items: &[SmartItem], rule: Rule) -> Titles {
        titles(&evaluate(items, &playlist(vec![rule])).unwrap())
    }

    #[test]
    fn text_operators_match_case_diacritics_and_unicode() {
        let mut cafe = item("cafe.mkv", Some("Café"));
        cafe.genres = vec!["Sci-Fi".into(), "DRAMA".into()];
        let mut moscow = item("moscow.mkv", Some("Москва"));
        moscow.path = PathBuf::from("C:/lib/Москва/Café.mkv");
        let items = vec![cafe, moscow];

        assert_eq!(
            rules(&items, Rule::new(Field::Title, Operator::Eq, "cafe\u{301}")),
            vec!["Café"]
        );
        assert_eq!(
            rules(&items, Rule::new(Field::Title, Operator::Ne, "МОСКВА")),
            vec!["Café"]
        );
        assert_eq!(
            rules(&items, Rule::new(Field::Title, Operator::Contains, "afé")),
            vec!["Café"]
        );
        assert_eq!(
            rules(&items, Rule::new(Field::Title, Operator::Starts, "МОС")),
            vec!["Москва"]
        );
        assert_eq!(
            rules(
                &items,
                Rule::new(Field::Genre, Operator::Contains, "sci fi")
            ),
            vec!["Café"]
        );
        assert_eq!(
            rules(
                &items,
                Rule::new(Field::Genre, Operator::In, "drama, comedy")
            ),
            vec!["Café"]
        );
        assert_eq!(
            rules(&items, Rule::new(Field::Path, Operator::Contains, "москва")),
            vec!["Москва"]
        );
    }

    #[test]
    fn numeric_operators_cover_year_runtime_rating_and_dates() {
        let mut a = item("a.mkv", Some("A"));
        a.year = Some(1999);
        a.runtime_secs = Some(7200);
        a.rating = Some(8.5);
        a.last_played = Some(1_700_000_000);
        a.date_added = Some(1_600_000_000);
        let mut b = item("b.mkv", Some("B"));
        b.year = Some(2010);
        b.runtime_secs = Some(3600);
        b.rating = Some(6.0);
        b.last_played = Some(1_800_000_000);
        b.date_added = Some(1_500_000_000);
        let items = vec![a, b];

        assert_eq!(
            rules(&items, Rule::new(Field::Year, Operator::Gt, "2000")),
            vec!["B"]
        );
        assert_eq!(
            rules(&items, Rule::new(Field::Year, Operator::Lt, "2000")),
            vec!["A"]
        );
        assert_eq!(
            rules(
                &items,
                Rule::new(Field::Year, Operator::Between, "1999..2010")
            ),
            vec!["A", "B"]
        );
        assert_eq!(
            rules(&items, Rule::new(Field::Year, Operator::In, "1999, 2020")),
            vec!["A"]
        );
        assert_eq!(
            rules(&items, Rule::new(Field::Year, Operator::Eq, "1999")),
            vec!["A"]
        );
        assert_eq!(
            rules(&items, Rule::new(Field::Year, Operator::Ne, "1999")),
            vec!["B"]
        );
        assert_eq!(
            rules(&items, Rule::new(Field::Runtime, Operator::Gt, "6000")),
            vec!["A"]
        );
        assert_eq!(
            rules(&items, Rule::new(Field::Rating, Operator::Lt, "7")),
            vec!["B"]
        );
        assert_eq!(
            rules(
                &items,
                Rule::new(Field::LastPlayed, Operator::Gt, "2024-01-01")
            ),
            vec!["B"]
        );
        assert_eq!(
            rules(
                &items,
                Rule::new(
                    Field::DateAdded,
                    Operator::Between,
                    "2020-01-01..2021-12-31"
                )
            ),
            vec!["A"]
        );
        assert_eq!(
            rules(
                &items,
                Rule::new(
                    Field::DateAdded,
                    Operator::Between,
                    "2020-09-13T12:26:40Z..2020-09-13T12:26:41Z"
                )
            ),
            vec!["A"]
        );
    }

    #[test]
    fn all_and_any_match_modes() {
        let mut a = item("a.mkv", Some("Alpha"));
        a.year = Some(1999);
        let mut b = item("b.mkv", Some("Beta"));
        b.year = Some(2010);
        let items = vec![a, b];
        let year = Rule::new(Field::Year, Operator::Lt, "2000");
        let title = Rule::new(Field::Title, Operator::Eq, "Beta");

        let mut all = playlist(vec![year.clone(), title.clone()]);
        assert!(evaluate(&items, &all).unwrap().is_empty());
        all.match_mode = MatchMode::Any;
        assert_eq!(
            titles(&evaluate(&items, &all).unwrap()),
            vec!["Alpha", "Beta"]
        );
    }

    #[test]
    fn null_fields_never_satisfy_a_rule() {
        let empty = item("empty.mkv", None);
        let mut filled = item("filled.mkv", Some("Filled"));
        filled.year = Some(2001);
        filled.genres = vec!["Drama".into()];
        filled.rating = Some(7.0);
        filled.last_played = Some(100);
        filled.date_added = Some(100);
        let items = vec![empty, filled];

        for rule in [
            Rule::new(Field::Title, Operator::Ne, "nothing"),
            Rule::new(Field::Year, Operator::Ne, "1999"),
            Rule::new(Field::Rating, Operator::Gt, "1"),
            Rule::new(Field::LastPlayed, Operator::Lt, "9999"),
            Rule::new(Field::DateAdded, Operator::Between, "0..9999"),
            Rule::new(Field::Genre, Operator::Contains, "drama"),
        ] {
            assert_eq!(rules(&items, rule.clone()), vec!["Filled"], "{rule:?}");
            let mut any = playlist(vec![rule]);
            any.match_mode = MatchMode::Any;
            assert_eq!(titles(&evaluate(&items, &any).unwrap()), vec!["Filled"]);
        }
    }

    #[test]
    fn watched_and_kind_rules() {
        let mut watched = item("watched.mkv", Some("Watched"));
        watched.watched = true;
        watched.kind = MediaKind::Episode;
        let mut other = item("other.mkv", Some("Other"));
        other.kind = MediaKind::Other;
        let items = vec![watched, other];

        assert_eq!(
            rules(&items, Rule::new(Field::Watched, Operator::Eq, "true")),
            vec!["Watched"]
        );
        assert_eq!(
            rules(&items, Rule::new(Field::Watched, Operator::Ne, "true")),
            vec!["Other"]
        );
        assert_eq!(
            rules(
                &items,
                Rule::new(Field::Kind, Operator::In, "episode, movie")
            ),
            vec!["Watched"]
        );
        assert_eq!(
            rules(&items, Rule::new(Field::Kind, Operator::Contains, "oth")),
            vec!["Other"]
        );
    }

    #[test]
    fn sorting_by_every_field_is_deterministic_with_nulls_last() {
        let mut a = item("a.mkv", Some("Zulu"));
        a.year = Some(1999);
        a.runtime_secs = Some(100);
        a.rating = Some(5.0);
        a.date_added = Some(10);
        a.last_played = Some(20);
        let mut b = item("b.mkv", Some("alpha"));
        b.year = Some(2010);
        b.runtime_secs = Some(60);
        b.rating = Some(9.0);
        b.date_added = Some(30);
        b.last_played = Some(5);
        let missing = item("missing.mkv", None);
        let items = vec![a.clone(), missing.clone(), b.clone()];

        for (field, expected) in [
            (SortField::Title, vec!["alpha", "Zulu", ""]),
            (SortField::Year, vec!["Zulu", "alpha", ""]),
            (SortField::Added, vec!["Zulu", "alpha", ""]),
            (SortField::LastPlayed, vec!["alpha", "Zulu", ""]),
            (SortField::Runtime, vec!["alpha", "Zulu", ""]),
            (SortField::Rating, vec!["Zulu", "alpha", ""]),
        ] {
            let mut definition = playlist(Vec::new());
            definition.sort = field;
            assert_eq!(
                titles(&evaluate(&items, &definition).unwrap()),
                expected,
                "ascending {field:?}"
            );
            definition.descending = true;
            let mut reversed: Vec<_> = expected[..2].iter().rev().copied().collect();
            reversed.push("");
            assert_eq!(
                titles(&evaluate(&items, &definition).unwrap()),
                reversed,
                "descending {field:?}"
            );
        }
        let forward = evaluate(&items, &playlist(Vec::new())).unwrap();
        let reverse = evaluate(&[missing, b, a], &playlist(Vec::new())).unwrap();
        assert_eq!(forward, reverse);
    }

    #[test]
    fn seeded_shuffle_is_repeatable_and_limit_caps_results() {
        let items: Vec<_> = (0..12)
            .map(|index| item(&format!("{index}.mkv"), Some(&format!("T{index}"))))
            .collect();
        let mut first = playlist(Vec::new());
        first.shuffle_seed = Some(42);
        first.limit = 5;
        let mut second = first.clone();
        second.shuffle_seed = Some(7);

        let a = evaluate(&items, &first).unwrap();
        assert_eq!(a.len(), 5);
        let reversed_input: Vec<_> = items.iter().rev().cloned().collect();
        assert_eq!(a, evaluate(&reversed_input, &first).unwrap());
        assert_ne!(a, evaluate(&items, &second).unwrap());

        let preview = preview(&items, &first).unwrap();
        assert_eq!(preview.total, 12);
        assert_eq!(preview.matched, 12);
        assert_eq!(preview.returned, 5);
    }

    #[test]
    fn preview_counts_each_rule_and_explains_it() {
        let mut a = item("a.mkv", Some("Arrival"));
        a.year = Some(2016);
        let mut b = item("b.mkv", Some("Alien"));
        b.year = Some(1979);
        let items = vec![a, b];
        let definition = playlist(vec![
            Rule::new(Field::Title, Operator::Starts, "arr"),
            Rule::new(Field::Year, Operator::Gt, "2000"),
        ]);
        let preview = preview(&items, &definition).unwrap();

        assert_eq!(preview.total, 2);
        assert_eq!(preview.matched, 1);
        assert_eq!(preview.returned, 1);
        assert_eq!(preview.per_rule.len(), 2);
        assert_eq!(preview.per_rule[0].matched, 1);
        assert_eq!(preview.per_rule[0].description, "title starts with \"arr\"");
        assert_eq!(preview.per_rule[1].matched, 1);
        assert!(summarize(&definition).contains("title starts with \"arr\" and year > 2000"));
        let mut any = definition.clone();
        any.match_mode = MatchMode::Any;
        assert!(summarize(&any).contains("title starts with \"arr\" or year > 2000"));
    }

    #[test]
    fn validation_rejects_bad_rules_and_limits() {
        let mut definition = playlist(vec![Rule::new(Field::Title, Operator::Eq, "x")]);
        definition.name = String::new();
        assert!(validate(&definition).is_err());
        definition.name = "Ok".into();

        let bad = [
            Rule::new(Field::Title, Operator::Gt, "x"),
            Rule::new(Field::Year, Operator::Contains, "1999"),
            Rule::new(Field::Watched, Operator::In, "true"),
            Rule::new(Field::Watched, Operator::Eq, "maybe"),
            Rule::new(Field::Title, Operator::Eq, ""),
            Rule::new(Field::Title, Operator::Contains, "!!"),
            Rule::new(Field::Year, Operator::Eq, "abc"),
            Rule::new(Field::Runtime, Operator::Eq, "-1"),
            Rule::new(Field::Year, Operator::Between, "2020..1999"),
            Rule::new(Field::DateAdded, Operator::Gt, "2020-13-01"),
            Rule::new(Field::Kind, Operator::Eq, "cartoon"),
        ];
        for rule in bad {
            let error = validate(&playlist(vec![rule.clone()])).unwrap_err();
            assert!(error.contains("rule 0"), "{rule:?}: {error}");
        }
        let mut too_many = playlist(Vec::new());
        too_many.rules = vec![Rule::new(Field::Title, Operator::Eq, "x"); MAX_RULES + 1];
        assert!(validate(&too_many).unwrap_err().contains("rules"));
        for limit in [0, MAX_RESULTS + 1] {
            let mut invalid = playlist(Vec::new());
            invalid.limit = limit;
            assert!(validate(&invalid).is_err());
        }
        assert!(validate(&playlist(vec![Rule::new(
            Field::DateAdded,
            Operator::Eq,
            "2024-02-29"
        )]))
        .is_ok());
    }

    #[test]
    fn json_roundtrip_keeps_all_fields_and_rejects_bad_inputs() {
        let mut definition = playlist(vec![
            Rule::new(Field::Genre, Operator::In, "drama, sci-fi"),
            Rule::new(Field::Rating, Operator::Between, "7..9.5"),
        ]);
        definition.match_mode = MatchMode::Any;
        definition.sort = SortField::Rating;
        definition.descending = true;
        definition.shuffle_seed = Some(99);
        definition.limit = 25;

        let json = export_json(&definition).unwrap();
        assert!(json.contains("\"version\": 1"));
        assert_eq!(import_json(&json).unwrap(), definition);

        let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
        value["version"] = serde_json::json!(2);
        assert!(import_json(&value.to_string())
            .unwrap_err()
            .contains("version"));
        assert!(import_json("{ not json").is_err());
        assert!(import_json(&"x".repeat(MAX_JSON_BYTES + 1)).is_err());
        value["version"] = serde_json::json!(1);
        value["rules"][0]["operator"] = serde_json::json!("gt");
        assert!(import_json(&value.to_string()).is_err());
        assert!(export_json(&playlist(vec![Rule::new(Field::Title, Operator::Eq, "x")])).is_ok());
    }

    #[test]
    fn from_library_copies_metadata_and_supplied_watch_state() {
        let library = LibraryItem {
            path: PathBuf::from("C:/lib/Arrival.mkv"),
            kind: MediaKind::Movie,
            metadata: LocalMetadata {
                title: Some("Arrival".into()),
                year: Some(2016),
                genres: vec!["Drama".into()],
                runtime_secs: Some(6960),
                ..Default::default()
            },
            metadata_issue: None,
            sidecars: Default::default(),
        };
        let item = SmartItem::from_library(
            &library,
            WatchMetadata {
                watched: true,
                last_played: Some(42),
                rating: Some(8.5),
                date_added: Some(7),
            },
        );
        assert_eq!(item.title.as_deref(), Some("Arrival"));
        assert_eq!(item.runtime_secs, Some(6960));
        assert_eq!(item.rating, Some(8.5));
        assert_eq!(item.date_added, Some(7));
        assert!(item.watched);
        assert_eq!(item.last_played, Some(42));
    }
}

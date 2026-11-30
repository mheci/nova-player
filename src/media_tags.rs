//! UI-free embedded tag extraction from ffprobe JSON.
//!
//! The caller runs ffprobe (see [`crate::probe`]) and supplies its JSON; this
//! module only parses text and merges values. It never spawns a process or
//! touches the filesystem, database, or GPUI.

use std::fmt;

use serde_json::Value;

use crate::library::LocalMetadata;

const MAX_JSON_BYTES: usize = 8 * 1024 * 1024;
const MAX_TAG_OBJECTS: usize = 32;
const MAX_TAGS_PER_OBJECT: usize = 128;
const MAX_KEY_CHARS: usize = 128;
const MAX_VALUE_CHARS: usize = 1024;
const MAX_TEXT_CHARS: usize = 256;
const MAX_CODE_CHARS: usize = 32;
const MAX_GENRES: usize = 32;
const MAX_GENRE_CHARS: usize = 128;
const MAX_LIST_ITEMS: usize = 8;
const MIN_YEAR: u32 = 1888;
const MAX_YEAR: u32 = 2100;
const MAX_TRACK: u32 = 9999;
const MAX_DISC: u32 = 99;
const MAX_SEASON: u32 = 99;
const MAX_EPISODE: u32 = 9999;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagErrorKind {
    InvalidJson,
    UnexpectedShape,
    TooLarge,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagError {
    pub kind: TagErrorKind,
    pub message: String,
}

impl TagError {
    fn new(kind: TagErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl fmt::Display for TagError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TagError {}

/// The subset of embedded tags Nova understands. Missing tags stay `None` so
/// callers can apply their own precedence instead of guessing from defaults.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EmbeddedTags {
    pub title: Option<String>,
    pub show_title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub year: Option<u32>,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub track: Option<u32>,
    pub track_total: Option<u32>,
    pub disc: Option<u32>,
    pub disc_total: Option<u32>,
    pub genres: Vec<String>,
    /// First non-empty of description, synopsis, then comment.
    pub plot: Option<String>,
    pub comment: Option<String>,
    pub description: Option<String>,
    pub synopsis: Option<String>,
    pub encoder: Option<String>,
    pub language: Option<String>,
}

impl EmbeddedTags {
    /// Fill only fields missing from `target`; existing values are never
    /// replaced. Safe to call on metadata that already contains NFO values.
    pub fn merge_into(&self, target: &mut LocalMetadata) {
        merge_metadata(target, &LocalMetadata::from(self), false);
    }

    /// Compose filename hints, embedded tags and NFO with precedence
    /// `NFO > embedded tags > filename`. Pass metadata that holds only the
    /// filename-derived values as `filename`; absent values are left alone.
    pub fn merge_with(&self, filename: &LocalMetadata, nfo: &LocalMetadata) -> LocalMetadata {
        let mut merged = filename.clone();
        merge_metadata(&mut merged, &LocalMetadata::from(self), true);
        merge_metadata(&mut merged, nfo, true);
        merged
    }
}

impl From<&EmbeddedTags> for LocalMetadata {
    fn from(tags: &EmbeddedTags) -> Self {
        Self {
            title: tags.title.clone(),
            show_title: tags.show_title.clone(),
            year: tags.year,
            season: tags.season,
            episode: tags.episode,
            plot: tags
                .plot
                .clone()
                .or_else(|| tags.description.clone())
                .or_else(|| tags.synopsis.clone())
                .or_else(|| tags.comment.clone()),
            genres: tags.genres.clone(),
            ..Default::default()
        }
    }
}

/// Parse the stdout of `ffprobe -show_format -show_streams -print_format json`.
pub fn parse_ffprobe_json(json: &str) -> Result<EmbeddedTags, TagError> {
    if json.len() > MAX_JSON_BYTES {
        return Err(TagError::new(
            TagErrorKind::TooLarge,
            format!("ffprobe JSON exceeds the {MAX_JSON_BYTES}-byte limit"),
        ));
    }
    let value: Value = serde_json::from_str(json).map_err(|error| {
        TagError::new(
            TagErrorKind::InvalidJson,
            format!("invalid ffprobe JSON: {error}"),
        )
    })?;
    if !value.is_object() {
        return Err(TagError::new(
            TagErrorKind::UnexpectedShape,
            "ffprobe JSON must be an object",
        ));
    }
    Ok(from_probe_value(&value))
}

/// Extract tags from an already parsed ffprobe JSON value. Malformed shapes are
/// treated as "no tags" so one unusual stream cannot fail a library scan.
pub fn from_probe_value(value: &Value) -> EmbeddedTags {
    let mut tags = EmbeddedTags::default();
    let mut objects = 0usize;
    if let Some(format) = value.get("format") {
        collect_tags(format, &mut tags, &mut objects);
    }
    if let Some(streams) = value.get("streams").and_then(Value::as_array) {
        for stream in streams.iter().take(MAX_TAG_OBJECTS.saturating_sub(objects)) {
            let is_audio = stream
                .get("codec_type")
                .and_then(Value::as_str)
                .is_some_and(|kind| kind.eq_ignore_ascii_case("audio"));
            let mut stream_tags = EmbeddedTags::default();
            collect_tags(stream, &mut stream_tags, &mut objects);
            if is_audio && stream_tags.language.is_some() {
                tags.language = stream_tags.language.clone();
            }
            merge_tags(&mut tags, stream_tags);
        }
    }
    tags.plot = tags
        .description
        .clone()
        .or_else(|| tags.synopsis.clone())
        .or_else(|| tags.comment.clone());
    tags
}

#[derive(Debug, Clone, Copy)]
enum Field {
    Title,
    ShowTitle,
    Artist,
    Album,
    AlbumArtist,
    Year,
    Season,
    Episode,
    Track,
    Disc,
    Genre,
    Comment,
    Description,
    Synopsis,
    Encoder,
    Language,
}

// ffprobe spells container atoms in many ways: Matroska TITLE/ARTIST, MP4
// ©nam/©ART and AVI INAM/IART. Keys are matched case-insensitively.
const TAG_ALIASES: &[(&str, Field)] = &[
    ("title", Field::Title),
    ("©nam", Field::Title),
    ("inam", Field::Title),
    ("show_title", Field::ShowTitle),
    ("showtitle", Field::ShowTitle),
    ("tvshow", Field::ShowTitle),
    ("show", Field::ShowTitle),
    ("tvsh", Field::ShowTitle),
    ("artist", Field::Artist),
    ("©art", Field::Artist),
    ("iart", Field::Artist),
    ("performer", Field::Artist),
    ("album", Field::Album),
    ("©alb", Field::Album),
    ("iprd", Field::Album),
    ("album_artist", Field::AlbumArtist),
    ("albumartist", Field::AlbumArtist),
    ("album artist", Field::AlbumArtist),
    ("aart", Field::AlbumArtist),
    ("year", Field::Year),
    ("date", Field::Year),
    ("©day", Field::Year),
    ("icrd", Field::Year),
    ("season", Field::Season),
    ("tvsn", Field::Season),
    ("episode", Field::Episode),
    ("tves", Field::Episode),
    ("track", Field::Track),
    ("tracknumber", Field::Track),
    ("trkn", Field::Track),
    ("disc", Field::Disc),
    ("discnumber", Field::Disc),
    ("disk", Field::Disc),
    ("genre", Field::Genre),
    ("©gen", Field::Genre),
    ("ignr", Field::Genre),
    ("comment", Field::Comment),
    ("©cmt", Field::Comment),
    ("icmt", Field::Comment),
    ("description", Field::Description),
    ("desc", Field::Description),
    ("idsc", Field::Description),
    ("synopsis", Field::Synopsis),
    ("plot", Field::Synopsis),
    ("encoder", Field::Encoder),
    ("©too", Field::Encoder),
    ("isft", Field::Encoder),
    ("writing_application", Field::Encoder),
    ("writingapp", Field::Encoder),
    ("language", Field::Language),
    ("lang", Field::Language),
];

fn field_for_key(key: &str) -> Option<Field> {
    TAG_ALIASES
        .iter()
        .find(|(alias, _)| alias.eq_ignore_ascii_case(key))
        .map(|(_, field)| *field)
}

fn collect_tags(object: &Value, tags: &mut EmbeddedTags, objects: &mut usize) {
    let Some(entries) = object.get("tags").and_then(Value::as_object) else {
        return;
    };
    if *objects >= MAX_TAG_OBJECTS {
        return;
    }
    *objects += 1;
    let mut seen = 0usize;
    for (key, raw) in entries {
        if seen >= MAX_TAGS_PER_OBJECT || key.len() > MAX_KEY_CHARS {
            continue;
        }
        let Some(field) = field_for_key(key) else {
            continue;
        };
        seen += 1;
        let Some(value) = clean_value(raw) else {
            continue;
        };
        set_field(tags, field, &value);
    }
}

fn set_field(tags: &mut EmbeddedTags, field: Field, value: &str) {
    match field {
        Field::Title => set_text(&mut tags.title, value, MAX_VALUE_CHARS),
        Field::ShowTitle => set_text(&mut tags.show_title, value, MAX_TEXT_CHARS),
        Field::Artist => set_list(&mut tags.artist, value, MAX_TEXT_CHARS),
        Field::Album => set_text(&mut tags.album, value, MAX_TEXT_CHARS),
        Field::AlbumArtist => set_list(&mut tags.album_artist, value, MAX_TEXT_CHARS),
        Field::Year if tags.year.is_none() => tags.year = parse_year(value),
        Field::Season if tags.season.is_none() => {
            tags.season = leading_number(value, MAX_SEASON);
        }
        Field::Episode if tags.episode.is_none() => {
            tags.episode = leading_number(value, MAX_EPISODE);
        }
        Field::Track if tags.track.is_none() => {
            (tags.track, tags.track_total) = parse_number_pair(value, MAX_TRACK);
        }
        Field::Disc if tags.disc.is_none() => {
            (tags.disc, tags.disc_total) = parse_number_pair(value, MAX_DISC);
        }
        Field::Genre => push_genres(&mut tags.genres, value),
        Field::Comment => set_text(&mut tags.comment, value, MAX_VALUE_CHARS),
        Field::Description => set_text(&mut tags.description, value, MAX_VALUE_CHARS),
        Field::Synopsis => set_text(&mut tags.synopsis, value, MAX_VALUE_CHARS),
        Field::Encoder => set_text(&mut tags.encoder, value, MAX_TEXT_CHARS),
        Field::Language => set_text(&mut tags.language, value, MAX_CODE_CHARS),
        _ => {}
    }
}

/// Drop control characters, collapse whitespace, skip binary-ish values and
/// bound the returned text without splitting Unicode code points.
fn clean_value(raw: &Value) -> Option<String> {
    let raw = raw.as_str()?;
    if raw.contains('\u{fffd}') {
        return None;
    }
    let mut out = String::with_capacity(raw.len().min(MAX_VALUE_CHARS));
    let mut count = 0usize;
    let mut pending_space = false;
    for ch in raw.chars() {
        if count == MAX_VALUE_CHARS {
            break;
        }
        if ch.is_control() || ch.is_whitespace() {
            pending_space = !out.is_empty();
            continue;
        }
        if pending_space {
            out.push(' ');
            count += 1;
            pending_space = false;
        }
        out.push(ch);
        count += 1;
    }
    (!out.is_empty()).then_some(out)
}

fn set_text(slot: &mut Option<String>, value: &str, limit: usize) {
    if slot.is_none() {
        *slot = Some(value.chars().take(limit).collect());
    }
}

/// Semicolon-separated values are normalised to `"; "`. A slash is left alone:
/// it is a valid part of names such as `AC/DC`.
fn set_list(slot: &mut Option<String>, value: &str, limit: usize) {
    if slot.is_some() {
        return;
    }
    let joined = value
        .split(';')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .take(MAX_LIST_ITEMS)
        .collect::<Vec<_>>()
        .join("; ");
    if !joined.is_empty() {
        *slot = Some(joined.chars().take(limit).collect());
    }
}

fn push_genres(out: &mut Vec<String>, value: &str) {
    for part in value.split([';', '/']) {
        if out.len() == MAX_GENRES {
            return;
        }
        let genre = part.trim();
        if genre.is_empty() || genre.chars().count() > MAX_GENRE_CHARS {
            continue;
        }
        if !out
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(genre))
        {
            out.push(genre.to_owned());
        }
    }
}

fn parse_year(value: &str) -> Option<u32> {
    let bytes = value.as_bytes();
    for start in 0..bytes.len().saturating_sub(3) {
        if bytes[start..start + 4].iter().all(u8::is_ascii_digit) {
            let year: u32 = value[start..start + 4].parse().ok()?;
            if (MIN_YEAR..=MAX_YEAR).contains(&year) {
                return Some(year);
            }
        }
    }
    None
}

fn leading_number(value: &str, max: u32) -> Option<u32> {
    let digits: String = value
        .trim()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    let number: u32 = digits.parse().ok()?;
    (number > 0 && number <= max).then_some(number)
}

fn parse_number_pair(value: &str, max: u32) -> (Option<u32>, Option<u32>) {
    let mut parts = value.split(['/', ';']);
    let first = parts.next().and_then(|part| leading_number(part, max));
    let total = parts.next().and_then(|part| leading_number(part, max));
    (first, total)
}

fn set_text_if_missing(target: &mut Option<String>, source: Option<String>) {
    if target.as_deref().is_none_or(str::is_empty) && source.is_some() {
        *target = source;
    }
}

/// `overwrite = false` fills gaps; `true` lets present `source` values win.
fn merge_metadata(target: &mut LocalMetadata, source: &LocalMetadata, overwrite: bool) {
    let take = |present: bool, missing: bool| present && (overwrite || missing);
    if take(source.title.is_some(), target.title.is_none()) {
        target.title = source.title.clone();
    }
    if take(source.show_title.is_some(), target.show_title.is_none()) {
        target.show_title = source.show_title.clone();
    }
    if take(source.year.is_some(), target.year.is_none()) {
        target.year = source.year;
    }
    if take(source.season.is_some(), target.season.is_none()) {
        target.season = source.season;
    }
    if take(source.episode.is_some(), target.episode.is_none()) {
        target.episode = source.episode;
    }
    if take(source.plot.is_some(), target.plot.is_none()) {
        target.plot = source.plot.clone();
    }
    if take(!source.genres.is_empty(), target.genres.is_empty()) {
        target.genres = source.genres.clone();
    }
}

fn merge_tags(target: &mut EmbeddedTags, source: EmbeddedTags) {
    set_text_if_missing(&mut target.title, source.title);
    set_text_if_missing(&mut target.show_title, source.show_title);
    set_text_if_missing(&mut target.artist, source.artist);
    set_text_if_missing(&mut target.album, source.album);
    set_text_if_missing(&mut target.album_artist, source.album_artist);
    set_text_if_missing(&mut target.comment, source.comment);
    set_text_if_missing(&mut target.description, source.description);
    set_text_if_missing(&mut target.synopsis, source.synopsis);
    set_text_if_missing(&mut target.encoder, source.encoder);
    set_text_if_missing(&mut target.language, source.language);
    if target.year.is_none() {
        target.year = source.year;
    }
    if target.season.is_none() {
        target.season = source.season;
    }
    if target.episode.is_none() {
        target.episode = source.episode;
    }
    if target.track.is_none() {
        target.track = source.track;
        target.track_total = source.track_total;
    }
    if target.disc.is_none() {
        target.disc = source.disc;
        target.disc_total = source.disc_total;
    }
    for genre in source.genres {
        if target.genres.len() == MAX_GENRES {
            break;
        }
        if !target
            .genres
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&genre))
        {
            target.genres.push(genre);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        from_probe_value, parse_ffprobe_json, EmbeddedTags, TagErrorKind, MAX_GENRES,
        MAX_JSON_BYTES, MAX_VALUE_CHARS,
    };
    use crate::library::{LocalMetadata, ParsedName};
    use serde_json::json;

    const MKV: &str = r#"{
        "format": {
            "filename": "Arrival.mkv",
            "tags": {
                "TITLE": "Arrival",
                "ARTIST": "Jóhann Jóhannsson",
                "ALBUM": "Arrival Soundtrack",
                "ALBUMARTIST": "Jóhann Jóhannsson",
                "DATE": "2016-11-11",
                "GENRE": "Science Fiction;Drama",
                "COMMENT": "A linguist learns the language.",
                "WRITING_APPLICATION": "libmakemkv v1.16"
            }
        },
        "streams": [
            { "index": 0, "codec_type": "video", "tags": { "language": "und", "title": "Video" } },
            { "index": 1, "codec_type": "audio", "tags": { "LANGUAGE": "eng", "title": "English" } }
        ]
    }"#;

    const MP4: &str = r#"{
        "format": {
            "tags": {
                "©nam": "The Pilot",
                "©ART": "Show Cast",
                "©alb": "Season 2",
                "aART": "Show Cast",
                "trkn": "5/12",
                "disk": "2/3",
                "©day": "2024-05-01",
                "©gen": "Comedy/Drama",
                "tvsh": "The Show",
                "tvsn": "2",
                "tves": "5",
                "©too": "Lavf60"
            }
        },
        "streams": [
            { "index": 0, "codec_type": "video", "codec_name": "h264" },
            { "index": 1, "codec_type": "audio", "tags": { "LANGUAGE": "eng" } }
        ]
    }"#;

    const AVI: &str = r#"{
        "format": {
            "tags": {
                "INAM": "Old Movie",
                "IART": "Some Actor",
                "IPRD": "Studio Album",
                "IGNR": "Action/Adventure",
                "ICRD": "1998",
                "ICMT": "Remastered",
                "IDSC": "Restored from the original print",
                "ISFT": "VirtualDub"
            }
        },
        "streams": []
    }"#;

    const AUDIO: &str = r#"{
        "format": {
            "format_name": "flac",
            "tags": {
                "title": "夜曲 — café 🎧",
                "artist": "Béla Fleck;Edgar Meyer",
                "album": "Live",
                "date": "2020-03-14",
                "track": "3/10",
                "disc": "1",
                "genre": "Jazz;Blues/Jazz",
                "synopsis": "A quiet duet",
                "description": "Recorded live in Tokyo",
                "ENCODER": "FLAC 1.4.3"
            }
        }
    }"#;

    #[test]
    fn parses_matroska_tags_and_audio_stream_language() {
        let tags = parse_ffprobe_json(MKV).unwrap();
        assert_eq!(tags.title.as_deref(), Some("Arrival"));
        assert_eq!(tags.artist.as_deref(), Some("Jóhann Jóhannsson"));
        assert_eq!(tags.album.as_deref(), Some("Arrival Soundtrack"));
        assert_eq!(tags.album_artist.as_deref(), Some("Jóhann Jóhannsson"));
        assert_eq!(tags.year, Some(2016));
        assert_eq!(tags.genres, ["Science Fiction", "Drama"]);
        assert_eq!(
            tags.plot.as_deref(),
            Some("A linguist learns the language.")
        );
        assert_eq!(tags.encoder.as_deref(), Some("libmakemkv v1.16"));
        assert_eq!(tags.language.as_deref(), Some("eng"));
        let local = LocalMetadata::from(&tags);
        assert_eq!(local.title.as_deref(), Some("Arrival"));
        assert_eq!(local.genres, tags.genres);
    }

    #[test]
    fn parses_mp4_atoms_track_disc_and_show_hints() {
        let tags = parse_ffprobe_json(MP4).unwrap();
        assert_eq!(tags.title.as_deref(), Some("The Pilot"));
        assert_eq!(tags.artist.as_deref(), Some("Show Cast"));
        assert_eq!(tags.album_artist.as_deref(), Some("Show Cast"));
        assert_eq!((tags.track, tags.track_total), (Some(5), Some(12)));
        assert_eq!((tags.disc, tags.disc_total), (Some(2), Some(3)));
        assert_eq!(tags.year, Some(2024));
        assert_eq!(tags.genres, ["Comedy", "Drama"]);
        assert_eq!(tags.show_title.as_deref(), Some("The Show"));
        assert_eq!((tags.season, tags.episode), (Some(2), Some(5)));
        assert_eq!(tags.encoder.as_deref(), Some("Lavf60"));
        assert_eq!(tags.language.as_deref(), Some("eng"));
    }

    #[test]
    fn parses_avi_fourcc_tags_with_description_precedence() {
        let tags = parse_ffprobe_json(AVI).unwrap();
        assert_eq!(tags.title.as_deref(), Some("Old Movie"));
        assert_eq!(tags.artist.as_deref(), Some("Some Actor"));
        assert_eq!(tags.album.as_deref(), Some("Studio Album"));
        assert_eq!(tags.genres, ["Action", "Adventure"]);
        assert_eq!(tags.year, Some(1998));
        assert_eq!(
            tags.plot.as_deref(),
            Some("Restored from the original print")
        );
        assert_eq!(tags.comment.as_deref(), Some("Remastered"));
        assert_eq!(tags.encoder.as_deref(), Some("VirtualDub"));
    }

    #[test]
    fn parses_audio_tags_keeping_unicode_and_semicolon_lists() {
        let tags = parse_ffprobe_json(AUDIO).unwrap();
        assert_eq!(tags.title.as_deref(), Some("夜曲 — café 🎧"));
        assert_eq!(tags.artist.as_deref(), Some("Béla Fleck; Edgar Meyer"));
        assert_eq!(tags.genres, ["Jazz", "Blues"]);
        assert_eq!(tags.year, Some(2020));
        assert_eq!((tags.track, tags.disc), (Some(3), Some(1)));
        assert_eq!(tags.plot.as_deref(), Some("Recorded live in Tokyo"));
        assert_eq!(tags.encoder.as_deref(), Some("FLAC 1.4.3"));
        assert_eq!(LocalMetadata::from(&tags).plot, tags.plot);
    }

    #[test]
    fn missing_or_unusable_tags_produce_empty_values() {
        for json in [
            "{}",
            r#"{"format":{}}"#,
            r#"{"format":{"tags":{}},"streams":[{"codec_type":"audio"}]}"#,
            r#"{"format":{"tags":{"unknown":"x","title":5,"genre":null,"date":true}}}"#,
            r#"{"streams":"not an array","chapters":[{"tags":{"title":"ignored"}}]}"#,
        ] {
            assert_eq!(
                parse_ffprobe_json(json).unwrap(),
                EmbeddedTags::default(),
                "{json}"
            );
        }
    }

    #[test]
    fn malformed_and_oversized_json_return_typed_errors() {
        let error = parse_ffprobe_json(r#"{"format":{"tags":"#).unwrap_err();
        assert_eq!(error.kind, TagErrorKind::InvalidJson);
        assert!(error.message.contains("invalid ffprobe JSON"));
        for json in ["null", "[]", "\"text\"", "42"] {
            assert_eq!(
                parse_ffprobe_json(json).unwrap_err().kind,
                TagErrorKind::UnexpectedShape,
                "{json}"
            );
        }
        let huge = format!(
            "{{\"format\":{{\"tags\":{{\"TITLE\":\"{}\"}}}}}}",
            "x".repeat(MAX_JSON_BYTES)
        );
        assert_eq!(
            parse_ffprobe_json(&huge).unwrap_err().kind,
            TagErrorKind::TooLarge
        );
    }

    #[test]
    fn huge_and_binary_values_are_bounded_or_ignored() {
        let genres = (0..100)
            .map(|index| format!("G{index}"))
            .collect::<Vec<_>>()
            .join(";");
        let value = json!({
            "format": {
                "tags": {
                    "TITLE": "x".repeat(MAX_VALUE_CHARS * 3),
                    "GENRE": genres,
                    "ARTIST": "One;Two;Three;Four;Five;Six;Seven;Eight;Nine",
                    "COMMENT": "\u{fffd} binary data",
                    "DESCRIPTION": 12345,
                    "ENCODER": { "binary": true },
                    "LANGUAGE": ["eng"],
                    "TRACK": "-1/999999"
                }
            }
        });
        let tags = from_probe_value(&value);
        assert_eq!(tags.title.unwrap().chars().count(), MAX_VALUE_CHARS);
        assert_eq!(tags.genres.len(), MAX_GENRES);
        assert_eq!(
            tags.artist.as_deref(),
            Some("One; Two; Three; Four; Five; Six; Seven; Eight")
        );
        assert_eq!(tags.comment, None);
        assert_eq!(tags.description, None);
        assert_eq!(tags.encoder, None);
        assert_eq!(tags.language, None);
        assert_eq!((tags.track, tags.track_total), (None, None));
    }

    #[test]
    fn control_characters_are_sanitized_and_slash_names_survive() {
        let tags = from_probe_value(&json!({
            "format": { "tags": {
                "title": "A\u{0}B\u{1}C\n D\tE",
                "genre": "Dra\u{0}ma/Jazz",
                "artist": "AC/DC"
            }}
        }));
        assert_eq!(tags.title.as_deref(), Some("A B C D E"));
        assert_eq!(tags.genres, ["Dra ma", "Jazz"]);
        assert_eq!(tags.artist.as_deref(), Some("AC/DC"));
    }

    #[test]
    fn first_usable_value_wins_across_format_and_streams() {
        let tags = from_probe_value(&json!({
            "format": { "tags": { "title": "Container", "genre": "Drama" } },
            "streams": [
                { "codec_type": "video", "tags": { "title": "Video track", "genre": "Comedy" } },
                { "codec_type": "audio", "tags": { "LANGUAGE": "fra" } },
                { "codec_type": "audio", "tags": { "language": "eng" } }
            ]
        }));
        assert_eq!(tags.title.as_deref(), Some("Container"));
        assert_eq!(tags.genres, ["Drama", "Comedy"]);
        assert_eq!(tags.language.as_deref(), Some("eng"));
    }

    #[test]
    fn merge_prefers_nfo_then_embedded_tags_then_filename() {
        let parsed = ParsedName {
            kind: crate::library::MediaKind::Movie,
            title: "Movie.1999".into(),
            show_title: None,
            year: Some(1999),
            season: None,
            episode: None,
        };
        let filename = LocalMetadata {
            title: Some(parsed.title.clone()),
            year: parsed.year,
            ..LocalMetadata::default()
        };
        let tags = EmbeddedTags {
            title: Some("Embedded Title".into()),
            year: Some(2016),
            plot: Some("Embedded plot".into()),
            genres: vec!["Action".into()],
            ..Default::default()
        };
        let nfo = LocalMetadata {
            title: Some("NFO Title".into()),
            year: Some(2018),
            ..Default::default()
        };

        let merged = tags.merge_with(&filename, &nfo);
        assert_eq!(merged.title.as_deref(), Some("NFO Title"));
        assert_eq!(merged.year, Some(2018));
        assert_eq!(merged.plot.as_deref(), Some("Embedded plot"));
        assert_eq!(merged.genres, ["Action"]);

        let without_nfo = tags.merge_with(&filename, &LocalMetadata::default());
        assert_eq!(without_nfo.title.as_deref(), Some("Embedded Title"));
        assert_eq!(without_nfo.year, Some(2016));

        let mut nfo_merged = LocalMetadata {
            title: Some("NFO Title".into()),
            year: Some(2018),
            plot: Some("NFO plot".into()),
            genres: vec!["NFO genre".into()],
            ..Default::default()
        };
        tags.merge_into(&mut nfo_merged);
        assert_eq!(nfo_merged.title.as_deref(), Some("NFO Title"));
        assert_eq!(nfo_merged.year, Some(2018));
        assert_eq!(nfo_merged.plot.as_deref(), Some("NFO plot"));
        assert_eq!(nfo_merged.genres, ["NFO genre"]);
    }
}

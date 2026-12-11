//! External subtitle auto-discovery with language & flag parsing.
//!
//! Discovers sidecar `.ass`, `.ssa`, `.srt`, `.vtt`, and `.sup` files next to a
//! media file (as well as inside `Subs/` or `Subtitles/` subdirectories), parsing
//! BCP-47 / ISO-639 language codes and `forced` / `sdh` / `hi` / `cc` / `default`
//! flags from the filename.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::model::DocumentFormat;

/// One discovered external subtitle file associated with a media item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredSubtitle {
    pub path: PathBuf,
    pub format: DocumentFormat,
    /// Normalized language tag (e.g. `"en"`, `"ja"`, `"zh-Hans"`, `"pt-BR"`), if detected.
    pub language: Option<String>,
    /// Extra descriptive suffix tokens (e.g. `"Signs"`, `"Commentary"`), if any.
    pub label: Option<String>,
    pub is_forced: bool,
    pub is_sdh: bool,
    pub is_default: bool,
}

/// Detect the [`DocumentFormat`] for a subtitle file extension (case-insensitive).
pub fn format_from_extension(ext: &str) -> Option<DocumentFormat> {
    match ext.trim_start_matches('.').to_ascii_lowercase().as_str() {
        "ass" | "ssa" => Some(DocumentFormat::Ass),
        "srt" => Some(DocumentFormat::Srt),
        "vtt" => Some(DocumentFormat::WebVtt),
        "sup" => Some(DocumentFormat::Pgs),
        _ => None,
    }
}

/// Discover matching external subtitle files for `media_path`.
///
/// Searches the media file's parent directory and standard `Subs/` / `Subtitles/`
/// subdirectories (including `Subs/<media_stem>/`). Results are deterministically
/// sorted by default flag, exact stem match, format quality (`.ass`/`.ssa` >
/// `.srt` > `.vtt` > `.sup`), forced flag, language, and filename.
pub fn discover_external_subtitles(media_path: impl AsRef<Path>) -> Vec<DiscoveredSubtitle> {
    let media_path = media_path.as_ref();
    let Some(parent) = media_path.parent() else {
        return Vec::new();
    };
    let Some(media_stem) = media_path.file_stem().and_then(|s| s.to_str()) else {
        return Vec::new();
    };
    if media_stem.is_empty() {
        return Vec::new();
    }
    let media_stem_lower = media_stem.to_ascii_lowercase();

    let mut seen_dirs: HashSet<PathBuf> = HashSet::new();
    let mut seen_files: HashSet<PathBuf> = HashSet::new();
    let mut results: Vec<(bool, DiscoveredSubtitle)> = Vec::new();

    // 1. Scan the media file's own directory (must match `<media_stem>` prefix).
    scan_directory(
        parent,
        &media_stem_lower,
        false,
        &mut seen_dirs,
        &mut seen_files,
        &mut results,
    );

    // 2. Scan `Subs/` and `Subtitles/` subdirectories.
    for sub_dir_name in ["Subs", "Subtitles", "subs", "subtitles"] {
        let sub_dir = parent.join(sub_dir_name);
        if !sub_dir.is_dir() {
            continue;
        }
        scan_directory(
            &sub_dir,
            &media_stem_lower,
            false,
            &mut seen_dirs,
            &mut seen_files,
            &mut results,
        );
        // Also check `Subs/<media_stem>/` where every subtitle file belongs to this media.
        let nested = sub_dir.join(media_stem);
        if nested.is_dir() {
            scan_directory(
                &nested,
                &media_stem_lower,
                true,
                &mut seen_dirs,
                &mut seen_files,
                &mut results,
            );
        }
    }

    results.sort_by(|(exact_a, a), (exact_b, b)| {
        b.is_default
            .cmp(&a.is_default)
            .then_with(|| exact_b.cmp(exact_a))
            .then_with(|| format_rank(a.format).cmp(&format_rank(b.format)))
            .then_with(|| a.is_forced.cmp(&b.is_forced))
            .then_with(|| a.language.cmp(&b.language))
            .then_with(|| a.path.cmp(&b.path))
    });

    results.into_iter().map(|(_, sub)| sub).collect()
}

fn scan_directory(
    dir: &Path,
    media_stem_lower: &str,
    accept_all_in_dir: bool,
    seen_dirs: &mut HashSet<PathBuf>,
    seen_files: &mut HashSet<PathBuf>,
    out: &mut Vec<(bool, DiscoveredSubtitle)>,
) {
    let canonical_dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    if !seen_dirs.insert(canonical_dir) {
        return;
    }

    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        let Some(format) = format_from_extension(ext) else {
            continue;
        };
        let Some(file_stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let file_stem_lower = file_stem.to_ascii_lowercase();

        let (exact_match, suffix) = if file_stem_lower == media_stem_lower {
            (true, "")
        } else if let Some(rest) = strip_stem_prefix(file_stem, media_stem_lower) {
            (false, rest)
        } else if accept_all_in_dir {
            (false, file_stem)
        } else {
            continue;
        };

        let canonical_file = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if !seen_files.insert(canonical_file) {
            continue;
        }

        let meta = parse_suffix_metadata(suffix);
        out.push((
            exact_match,
            DiscoveredSubtitle {
                path,
                format,
                language: meta.language,
                label: meta.label,
                is_forced: meta.is_forced,
                is_sdh: meta.is_sdh,
                is_default: meta.is_default,
            },
        ));
    }
}

fn strip_stem_prefix<'a>(file_stem: &'a str, media_stem_lower: &str) -> Option<&'a str> {
    if file_stem.len() <= media_stem_lower.len() {
        return None;
    }
    let prefix = file_stem.get(..media_stem_lower.len())?;
    if !prefix.eq_ignore_ascii_case(media_stem_lower) {
        return None;
    }
    let rest = &file_stem[media_stem_lower.len()..];
    let first = rest.as_bytes()[0];
    if matches!(first, b'.' | b'_' | b'-' | b' ') {
        Some(&rest[1..])
    } else {
        None
    }
}

fn format_rank(format: DocumentFormat) -> u8 {
    match format {
        DocumentFormat::Ass => 0,
        DocumentFormat::Srt => 1,
        DocumentFormat::WebVtt => 2,
        DocumentFormat::Pgs => 3,
    }
}

#[derive(Default)]
struct SuffixMeta {
    language: Option<String>,
    label: Option<String>,
    is_forced: bool,
    is_sdh: bool,
    is_default: bool,
}

/// Parse language tags and flags from a subtitle filename suffix (e.g. `"en.forced.sdh"`,
/// `"zh-Hans"`, `"jpn_commentary"`, `"pt-BR.default"`).
fn parse_suffix_metadata(suffix: &str) -> SuffixMeta {
    let mut meta = SuffixMeta::default();
    let mut label_parts: Vec<String> = Vec::new();

    for segment in suffix.split(['.', '_', ' ']) {
        let token = segment.trim();
        if token.is_empty() {
            continue;
        }
        let lower = token.to_ascii_lowercase();
        match lower.as_str() {
            "forced" | "force" => {
                meta.is_forced = true;
                continue;
            }
            "sdh" | "hi" | "cc" => {
                meta.is_sdh = true;
                continue;
            }
            "default" | "def" => {
                meta.is_default = true;
                continue;
            }
            _ => {}
        }

        if meta.language.is_none() {
            if let Some(lang) = normalize_language_tag(token) {
                meta.language = Some(lang);
                continue;
            }
        }

        // Handle hyphen-delimited tokens like `2-English` or `en-forced` if not a BCP-47 tag.
        if token.contains('-') {
            let mut consumed = false;
            for part in token.split('-') {
                let p_lower = part.to_ascii_lowercase();
                match p_lower.as_str() {
                    "forced" | "force" => {
                        meta.is_forced = true;
                        consumed = true;
                    }
                    "sdh" | "hi" | "cc" => {
                        meta.is_sdh = true;
                        consumed = true;
                    }
                    "default" | "def" => {
                        meta.is_default = true;
                        consumed = true;
                    }
                    _ if meta.language.is_none() => {
                        if let Some(lang) = normalize_language_tag(part) {
                            meta.language = Some(lang);
                            consumed = true;
                        } else if !part.chars().all(|c| c.is_ascii_digit()) {
                            label_parts.push(part.to_string());
                        }
                    }
                    _ => {
                        if !part.chars().all(|c| c.is_ascii_digit()) {
                            label_parts.push(part.to_string());
                        }
                    }
                }
            }
            if consumed {
                continue;
            }
        }

        if !token.chars().all(|c| c.is_ascii_digit()) {
            label_parts.push(token.to_string());
        }
    }

    if !label_parts.is_empty() {
        meta.label = Some(label_parts.join(" "));
    }
    meta
}

/// Normalize ISO-639-1, ISO-639-2/3, common language names, and BCP-47 tags
/// (e.g. `eng` -> `en`, `jpn` -> `ja`, `zh-hans` -> `zh-Hans`, `pt-br` -> `pt-BR`).
pub fn normalize_language_tag(token: &str) -> Option<String> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some((primary, subtag)) = trimmed.split_once('-') {
        let base = normalize_primary_language(primary)?;
        let sub_lower = subtag.to_ascii_lowercase();
        let formatted_sub = match sub_lower.as_str() {
            "hans" | "chs" | "sc" => "Hans".to_string(),
            "hant" | "cht" | "tc" => "Hant".to_string(),
            s if s.len() == 2 && s.chars().all(|c| c.is_ascii_alphabetic()) => {
                s.to_ascii_uppercase()
            }
            s if s.len() == 3 && s.chars().all(|c| c.is_ascii_digit()) => s.to_string(),
            s if s.len() == 4 && s.chars().all(|c| c.is_ascii_alphabetic()) => {
                let mut chars = s.chars();
                let first = chars.next().unwrap().to_ascii_uppercase();
                format!("{first}{}", chars.as_str())
            }
            _ => return None,
        };
        return Some(format!("{base}-{formatted_sub}"));
    }

    normalize_primary_language(trimmed).map(str::to_string)
}

fn normalize_primary_language(token: &str) -> Option<&'static str> {
    match token.to_ascii_lowercase().as_str() {
        "en" | "eng" | "english" => Some("en"),
        "ja" | "jp" | "jpn" | "japanese" => Some("ja"),
        "es" | "spa" | "spanish" => Some("es"),
        "fr" | "fra" | "fre" | "french" => Some("fr"),
        "de" | "deu" | "ger" | "german" => Some("de"),
        "it" | "ita" | "italian" => Some("it"),
        "pt" | "por" | "portuguese" => Some("pt"),
        "ru" | "rus" | "russian" => Some("ru"),
        "zh" | "zho" | "chi" | "chinese" => Some("zh"),
        "chs" | "sc" => Some("zh-Hans"),
        "cht" | "tc" => Some("zh-Hant"),
        "ko" | "kor" | "korean" => Some("ko"),
        "ar" | "ara" | "arabic" => Some("ar"),
        "nl" | "nld" | "dut" | "dutch" => Some("nl"),
        "pl" | "pol" | "polish" => Some("pl"),
        "tr" | "tur" | "turkish" => Some("tr"),
        "vi" | "vie" | "vietnamese" => Some("vi"),
        "th" | "tha" | "thai" => Some("th"),
        "id" | "ind" | "indonesian" => Some("id"),
        "sv" | "swe" | "swedish" => Some("sv"),
        "no" | "nor" | "nb" | "nob" | "norwegian" => Some("no"),
        "da" | "dan" | "danish" => Some("da"),
        "fi" | "fin" | "finnish" => Some("fi"),
        "cs" | "ces" | "cze" | "czech" => Some("cs"),
        "hu" | "hun" | "hungarian" => Some("hu"),
        "ro" | "ron" | "rum" | "romanian" => Some("ro"),
        "el" | "ell" | "gre" | "greek" => Some("el"),
        "he" | "heb" | "hebrew" => Some("he"),
        "uk" | "ukr" | "ukrainian" => Some("uk"),
        "hi" | "hin" | "hindi" => Some("hi"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_iso_and_bcp47_language_tags() {
        assert_eq!(normalize_language_tag("eng").as_deref(), Some("en"));
        assert_eq!(normalize_language_tag("jpn").as_deref(), Some("ja"));
        assert_eq!(
            normalize_language_tag("zh-hans").as_deref(),
            Some("zh-Hans")
        );
        assert_eq!(normalize_language_tag("pt-br").as_deref(), Some("pt-BR"));
        assert_eq!(normalize_language_tag("es-419").as_deref(), Some("es-419"));
        assert_eq!(normalize_language_tag("unknownxyz"), None);
    }

    #[test]
    fn parses_suffix_language_and_flags() {
        let m = parse_suffix_metadata("eng.forced.sdh");
        assert_eq!(m.language.as_deref(), Some("en"));
        assert!(m.is_forced);
        assert!(m.is_sdh);
        assert!(!m.is_default);

        let m2 = parse_suffix_metadata("zh-Hans.default.Signs");
        assert_eq!(m2.language.as_deref(), Some("zh-Hans"));
        assert!(m2.is_default);
        assert_eq!(m2.label.as_deref(), Some("Signs"));
    }
}

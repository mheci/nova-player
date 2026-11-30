//! UI-free subtitle sidecar discovery and encoding detection.
//!
//! Discovery looks only in the media's directory and its subtitle subfolders. It
//! returns metadata; text is decoded only from a bounded prefix, never from a
//! whole file, and unreadable/binary files are skipped rather than guessed at.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Bytes inspected for encoding and line-length checks.
const MAX_SNIFF_BYTES: usize = 64 * 1024;
/// Files above this size are not subtitle sidecars we are willing to inspect.
const MAX_FILE_BYTES: u64 = 20 * 1024 * 1024;
/// A subtitle line longer than this is treated as binary noise, not text.
const MAX_LINE_CHARS: usize = 4096;
const SUBTITLE_DIRS: &[&str] = &["subtitles", "subtitle", "subs", "sub"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SubtitleFormat {
    Srt,
    Ass,
    Vtt,
}

impl SubtitleFormat {
    fn from_extension(extension: &str) -> Option<Self> {
        match extension.to_ascii_lowercase().as_str() {
            "srt" => Some(Self::Srt),
            "ass" | "ssa" => Some(Self::Ass),
            "vtt" => Some(Self::Vtt),
            _ => None,
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Srt => "srt",
            Self::Ass => "ass",
            Self::Vtt => "vtt",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextEncoding {
    Utf8,
    Utf8Bom,
    Utf16Le,
    Utf16Be,
    Windows1252,
}

impl TextEncoding {
    /// Label suitable for display or for a decoder selection, notably the
    /// explicit `windows-1252` fallback.
    pub fn label(self) -> &'static str {
        match self {
            Self::Utf8 => "UTF-8",
            Self::Utf8Bom => "UTF-8 BOM",
            Self::Utf16Le => "UTF-16LE",
            Self::Utf16Be => "UTF-16BE",
            Self::Windows1252 => "windows-1252",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedPrefix {
    pub encoding: TextEncoding,
    /// BOM removed, CRLF/CR normalized to LF.
    pub text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NameInfo {
    /// Normalized ISO 639-2/T code (for example `eng`, `por`, `zho`).
    pub language: Option<String>,
    pub forced: bool,
    pub sdh: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleCandidate {
    pub path: PathBuf,
    pub language: Option<String>,
    pub format: SubtitleFormat,
    pub forced: bool,
    pub sdh: bool,
    pub encoding: TextEncoding,
}

/// Find subtitle sidecars for `media`, best first. Only regular files in the
/// media directory and its subtitle subfolders are considered; files that are
/// oversized, binary or undecodable are skipped.
pub fn discover(media: &Path) -> Vec<SubtitleCandidate> {
    let Some(dir) = media.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Vec::new();
    };
    let Some(stem) = media.file_stem().and_then(|s| s.to_str()) else {
        return Vec::new();
    };
    let stem = stem.to_lowercase();
    let prefix = format!("{stem}.");

    let mut dirs = vec![(dir.to_path_buf(), false)];
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let name = name.to_lowercase();
            if SUBTITLE_DIRS.contains(&name.as_str()) || name == stem {
                dirs.push((path, true));
            }
        }
    }

    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut ranked: Vec<(Rank, SubtitleCandidate)> = Vec::new();
    for (dir, in_subfolder) in dirs {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if (!kind.is_file() && !kind.is_symlink()) || !path.is_file() {
                continue;
            }
            let Some(extension) = path.extension().and_then(|e| e.to_str()) else {
                continue;
            };
            let Some(format) = SubtitleFormat::from_extension(extension) else {
                continue;
            };
            let Some(name) = path.file_stem().and_then(|n| n.to_str()) else {
                continue;
            };
            let name = name.to_lowercase();
            let (placement, suffix) = if name == stem {
                (0, "")
            } else if let Some(rest) = name.strip_prefix(&prefix) {
                (1, rest)
            } else if in_subfolder {
                (2, name.as_str())
            } else {
                continue;
            };
            let info = parse_name(suffix);
            if placement != 0 && info.language.is_none() {
                continue;
            }
            let Ok(decoded) = decode_prefix(&path) else {
                continue;
            };
            let candidate = SubtitleCandidate {
                path: path.clone(),
                language: info.language.clone(),
                format,
                forced: info.forced,
                sdh: info.sdh,
                encoding: decoded.encoding,
            };
            let rank = Rank {
                placement,
                location: u8::from(in_subfolder),
                forced: info.forced,
                sdh: info.sdh,
                suffix_len: suffix.len(),
                format: format as u8,
                name: path.to_string_lossy().to_lowercase(),
            };
            // One track per language/flags pair; exact stems are identified by path.
            let key = match &info.language {
                Some(language) => format!("{language}|{}|{}", info.forced, info.sdh),
                None => format!("path:{}", rank.name),
            };
            if let Some(&index) = seen.get(&key) {
                if rank < ranked[index].0 {
                    ranked[index] = (rank, candidate);
                }
            } else {
                seen.insert(key, ranked.len());
                ranked.push((rank, candidate));
            }
        }
    }
    ranked.sort_by(|a, b| a.0.cmp(&b.0));
    ranked.into_iter().map(|(_, candidate)| candidate).collect()
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Rank {
    placement: u8,
    location: u8,
    forced: bool,
    sdh: bool,
    suffix_len: usize,
    format: u8,
    name: String,
}

/// Extract language and flags from a filename suffix such as
/// `eng.forced.sdh` or `pt-BR`. Unrecognized tokens are ignored.
pub fn parse_name(stem: &str) -> NameInfo {
    let mut info = NameInfo::default();
    for token in stem.split(['.', '_', ' ']).filter(|t| !t.is_empty()) {
        for part in token.split('-').filter(|p| !p.is_empty()) {
            let lower = part.to_ascii_lowercase();
            if is_forced_token(&lower) {
                info.forced = true;
            } else if is_sdh_token(&lower) {
                info.sdh = true;
            } else if info.language.is_none() {
                info.language = normalize_language(&lower);
            }
        }
    }
    info
}

fn is_forced_token(token: &str) -> bool {
    token.contains("forced") || token == "force"
}

fn is_sdh_token(token: &str) -> bool {
    token.contains("sdh")
        || token.contains("hearing")
        || token.contains("impaired")
        || matches!(token, "cc" | "deaf")
}

/// Decode the bounded prefix of a subtitle file. Returns an error for missing,
/// oversized, binary or malformed files so callers never display guessed text.
pub fn decode_prefix(path: &Path) -> Result<DecodedPrefix, String> {
    let metadata = fs::metadata(path)
        .map_err(|e| format!("{}: could not inspect subtitle: {e}", path.display()))?;
    if !metadata.is_file() {
        return Err(format!(
            "{}: subtitle is not a regular file",
            path.display()
        ));
    }
    if metadata.len() > MAX_FILE_BYTES {
        return Err(format!(
            "{}: subtitle exceeds the {MAX_FILE_BYTES}-byte limit",
            path.display()
        ));
    }
    let file = File::open(path)
        .map_err(|e| format!("{}: could not open subtitle: {e}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(MAX_SNIFF_BYTES as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("{}: could not read subtitle: {e}", path.display()))?;

    let (encoding, text) = decode_bytes(&bytes)?;
    let text = normalize_newlines(&text);
    if text.is_empty() {
        return Err(format!("{}: subtitle prefix is empty", path.display()));
    }
    if !text
        .split('\n')
        .all(|line| line.chars().count() <= MAX_LINE_CHARS)
    {
        return Err(format!(
            "{}: subtitle contains an overlong line",
            path.display()
        ));
    }
    Ok(DecodedPrefix { encoding, text })
}

fn decode_bytes(bytes: &[u8]) -> Result<(TextEncoding, String), String> {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return strict_utf8(&bytes[3..])
            .map(|text| (TextEncoding::Utf8Bom, text))
            .map_err(|()| "invalid UTF-8 after BOM".to_owned());
    }
    // UTF-32 is deliberately unsupported; do not mistake it for UTF-16.
    if bytes.starts_with(&[0xFF, 0xFE, 0x00, 0x00]) || bytes.starts_with(&[0x00, 0x00, 0xFE, 0xFF])
    {
        return Err("UTF-32 subtitles are not supported".to_owned());
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        return decode_utf16(&bytes[2..], true).map(|text| (TextEncoding::Utf16Le, text));
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        return decode_utf16(&bytes[2..], false).map(|text| (TextEncoding::Utf16Be, text));
    }
    if !looks_like_text(bytes) {
        return Err("subtitle is binary, not text".to_owned());
    }
    match strict_utf8(bytes) {
        Ok(text) => Ok((TextEncoding::Utf8, text)),
        Err(()) => Ok((TextEncoding::Windows1252, decode_windows_1252(bytes))),
    }
}

fn strict_utf8(bytes: &[u8]) -> Result<String, ()> {
    match std::str::from_utf8(bytes) {
        Ok(text) => Ok(text.to_owned()),
        Err(error) if error.error_len().is_none() && error.valid_up_to() > 0 => {
            // A bounded prefix can split a multibyte character; keep the valid part.
            Ok(std::str::from_utf8(&bytes[..error.valid_up_to()])
                .map_err(|_| ())?
                .to_owned())
        }
        Err(_) => Err(()),
    }
}

fn decode_utf16(bytes: &[u8], little_endian: bool) -> Result<String, String> {
    let (pairs, _) = bytes.as_chunks::<2>();
    let mut units: Vec<u16> = pairs
        .iter()
        .map(|pair| {
            if little_endian {
                u16::from_le_bytes([pair[0], pair[1]])
            } else {
                u16::from_be_bytes([pair[0], pair[1]])
            }
        })
        .collect();
    // A bounded prefix can split a surrogate pair; drop the dangling high half.
    if units
        .last()
        .is_some_and(|unit| (0xD800..=0xDBFF).contains(unit))
    {
        units.pop();
    }
    String::from_utf16(&units).map_err(|_| "invalid UTF-16 subtitle".to_owned())
}

fn looks_like_text(bytes: &[u8]) -> bool {
    !bytes.is_empty()
        && !bytes.iter().any(|&byte| {
            byte == 0 || byte == 0x7f || (byte < 0x20 && !matches!(byte, b'\t' | b'\r' | b'\n'))
        })
}

fn normalize_newlines(text: &str) -> String {
    if !text.contains('\r') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(ch);
        }
    }
    out
}

const WINDOWS_1252_HIGH: [char; 32] = [
    '\u{20ac}', '\u{0081}', '\u{201a}', '\u{0192}', '\u{201e}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02c6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008d}', '\u{017d}', '\u{008f}',
    '\u{0090}', '\u{2018}', '\u{2019}', '\u{201c}', '\u{201d}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02dc}', '\u{2122}', '\u{0161}', '\u{203a}', '\u{0153}', '\u{009d}', '\u{017e}', '\u{0178}',
];

fn decode_windows_1252(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|&byte| match byte {
            0x80..=0x9f => WINDOWS_1252_HIGH[(byte - 0x80) as usize],
            _ => byte as char,
        })
        .collect()
}

/// ISO 639-1 two-letter codes mapped to their ISO 639-2/T three-letter code.
const ISO_639_1: &[(&str, &str)] = &[
    ("aa", "aaa"),
    ("ab", "abk"),
    ("ae", "ave"),
    ("af", "afr"),
    ("ak", "aka"),
    ("am", "amh"),
    ("an", "arg"),
    ("ar", "ara"),
    ("as", "asm"),
    ("av", "ava"),
    ("ay", "aym"),
    ("az", "aze"),
    ("ba", "bas"),
    ("be", "bel"),
    ("bg", "bul"),
    ("bh", "bih"),
    ("bi", "bis"),
    ("bm", "bam"),
    ("bn", "ben"),
    ("bo", "bod"),
    ("br", "bre"),
    ("bs", "bos"),
    ("ca", "cat"),
    ("ce", "che"),
    ("ch", "cha"),
    ("co", "cos"),
    ("cr", "cre"),
    ("cs", "ces"),
    ("cu", "chu"),
    ("cv", "chv"),
    ("cy", "cym"),
    ("da", "dan"),
    ("de", "deu"),
    ("dv", "div"),
    ("dz", "dzo"),
    ("ee", "ewe"),
    ("el", "ell"),
    ("en", "eng"),
    ("eo", "epo"),
    ("es", "spa"),
    ("et", "est"),
    ("eu", "eus"),
    ("fa", "fas"),
    ("ff", "ful"),
    ("fi", "fin"),
    ("fj", "fij"),
    ("fo", "fao"),
    ("fr", "fra"),
    ("fy", "fry"),
    ("ga", "gle"),
    ("gd", "gla"),
    ("gl", "glg"),
    ("gn", "grn"),
    ("gu", "guj"),
    ("gv", "glv"),
    ("ha", "hau"),
    ("he", "heb"),
    ("hi", "hin"),
    ("ho", "hmo"),
    ("hr", "hrv"),
    ("ht", "hat"),
    ("hu", "hun"),
    ("hy", "hye"),
    ("hz", "her"),
    ("ia", "ina"),
    ("id", "ind"),
    ("ie", "ile"),
    ("ig", "ibo"),
    ("ii", "iii"),
    ("ik", "ipk"),
    ("io", "ido"),
    ("is", "isl"),
    ("it", "ita"),
    ("iu", "iku"),
    ("ja", "jpn"),
    ("jv", "jav"),
    ("ka", "kat"),
    ("kg", "kon"),
    ("ki", "kik"),
    ("kj", "kuj"),
    ("kk", "kaz"),
    ("kl", "kal"),
    ("km", "khm"),
    ("kn", "kan"),
    ("ko", "kor"),
    ("kr", "kau"),
    ("ks", "kas"),
    ("ku", "kur"),
    ("kv", "kom"),
    ("kw", "cor"),
    ("ky", "kir"),
    ("la", "lat"),
    ("lb", "ltz"),
    ("lg", "lug"),
    ("li", "lim"),
    ("ln", "lin"),
    ("lo", "lao"),
    ("lt", "lit"),
    ("lu", "lub"),
    ("lv", "lav"),
    ("mg", "mlg"),
    ("mh", "mah"),
    ("mi", "mri"),
    ("mk", "mkd"),
    ("ml", "mal"),
    ("mn", "mon"),
    ("mr", "mar"),
    ("ms", "msa"),
    ("mt", "mlt"),
    ("my", "mya"),
    ("na", "nau"),
    ("nb", "nob"),
    ("nd", "nde"),
    ("ne", "nep"),
    ("ng", "ndo"),
    ("nl", "nld"),
    ("nn", "nno"),
    ("no", "nor"),
    ("nr", "nbl"),
    ("nv", "nav"),
    ("ny", "nya"),
    ("oc", "oci"),
    ("oj", "oji"),
    ("om", "orm"),
    ("or", "ori"),
    ("os", "oss"),
    ("pa", "pan"),
    ("pi", "pli"),
    ("pl", "pol"),
    ("ps", "pus"),
    ("pt", "por"),
    ("qu", "que"),
    ("rm", "roh"),
    ("rn", "run"),
    ("ro", "ron"),
    ("ru", "rus"),
    ("rw", "kin"),
    ("sa", "san"),
    ("sc", "srd"),
    ("sd", "snd"),
    ("se", "sme"),
    ("sg", "sag"),
    ("si", "sin"),
    ("sk", "slk"),
    ("sl", "slv"),
    ("sm", "smo"),
    ("sn", "sna"),
    ("so", "som"),
    ("sq", "sqi"),
    ("sr", "srp"),
    ("ss", "ssw"),
    ("st", "sot"),
    ("su", "sun"),
    ("sv", "swe"),
    ("sw", "swa"),
    ("ta", "tam"),
    ("te", "tel"),
    ("tg", "tgk"),
    ("th", "tha"),
    ("ti", "tir"),
    ("tk", "tuk"),
    ("tl", "tgl"),
    ("tn", "tsn"),
    ("to", "ton"),
    ("tr", "tur"),
    ("ts", "tso"),
    ("tt", "tat"),
    ("tw", "twi"),
    ("ty", "tah"),
    ("ug", "uig"),
    ("uk", "ukr"),
    ("ur", "urd"),
    ("uz", "uzb"),
    ("ve", "ven"),
    ("vi", "vie"),
    ("vo", "vol"),
    ("wa", "wln"),
    ("wo", "wol"),
    ("xh", "xho"),
    ("yi", "yid"),
    ("yo", "yor"),
    ("za", "zaq"),
    ("zh", "zho"),
    ("zu", "zul"),
];

/// ISO 639-2 bibliographic variants and common filename language names.
const LANGUAGE_ALIASES: &[(&str, &str)] = &[
    ("alb", "sqi"),
    ("arm", "hye"),
    ("baq", "eus"),
    ("bur", "mya"),
    ("chi", "zho"),
    ("cze", "ces"),
    ("dut", "nld"),
    ("fre", "fra"),
    ("geo", "kat"),
    ("ger", "deu"),
    ("ice", "isl"),
    ("mac", "mkd"),
    ("mao", "mri"),
    ("may", "msa"),
    ("per", "fas"),
    ("rum", "ron"),
    ("slo", "slk"),
    ("soc", "sot"),
    ("tib", "bod"),
    ("wel", "cym"),
    ("english", "eng"),
    ("french", "fra"),
    ("german", "deu"),
    ("spanish", "spa"),
    ("portuguese", "por"),
    ("brazilian", "por"),
    ("italian", "ita"),
    ("japanese", "jpn"),
    ("korean", "kor"),
    ("chinese", "zho"),
    ("russian", "rus"),
    ("dutch", "nld"),
    ("polish", "pol"),
    ("arabic", "ara"),
    ("hindi", "hin"),
    ("hebrew", "heb"),
    ("turkish", "tur"),
    ("thai", "tha"),
    ("vietnamese", "vie"),
    ("indonesian", "ind"),
    ("swedish", "swe"),
    ("danish", "dan"),
    ("norwegian", "nor"),
    ("finnish", "fin"),
    ("hungarian", "hun"),
    ("czech", "ces"),
    ("greek", "ell"),
    ("ukrainian", "ukr"),
    ("persian", "fas"),
    ("farsi", "fas"),
    ("romanian", "ron"),
    ("catalan", "cat"),
    ("croatian", "hrv"),
    ("serbian", "srp"),
    ("bulgarian", "bul"),
];

fn normalize_language(token: &str) -> Option<String> {
    let lower = token.to_ascii_lowercase();
    match lower.len() {
        2 => ISO_639_1
            .iter()
            .find(|(code, _)| *code == lower)
            .map(|(_, code)| (*code).to_owned()),
        3 => ISO_639_1
            .iter()
            .find(|(_, code)| *code == lower)
            .map(|(_, code)| (*code).to_owned())
            .or_else(|| {
                LANGUAGE_ALIASES
                    .iter()
                    .find(|(alias, _)| *alias == lower)
                    .map(|(_, code)| (*code).to_owned())
            }),
        _ => LANGUAGE_ALIASES
            .iter()
            .find(|(alias, _)| *alias == lower)
            .map(|(_, code)| (*code).to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            loop {
                let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir().join(format!(
                    "nova-sub-search-{label}-{}-{id}",
                    std::process::id()
                ));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("create temp directory: {e}"),
                }
            }
        }

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const ONE_CUE: &str = "1\r\n00:00:01,000 --> 00:00:02,000\r\nHello\r\n";

    fn write(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn name_flags_and_languages_are_parsed() {
        assert_eq!(
            parse_name("eng.forced.sdh"),
            NameInfo {
                language: Some("eng".into()),
                forced: true,
                sdh: true,
            }
        );
        assert_eq!(
            parse_name("movie.EN"),
            NameInfo {
                language: Some("eng".into()),
                forced: false,
                sdh: false,
            }
        );
        assert_eq!(
            parse_name("pt-BR"),
            NameInfo {
                language: Some("por".into()),
                ..NameInfo::default()
            }
        );
        assert_eq!(
            parse_name("zh-Hans"),
            NameInfo {
                language: Some("zho".into()),
                ..NameInfo::default()
            }
        );
        assert_eq!(
            parse_name("es-419"),
            NameInfo {
                language: Some("spa".into()),
                ..NameInfo::default()
            }
        );
        assert_eq!(
            parse_name("English.Hearing.Impaired"),
            NameInfo {
                language: Some("eng".into()),
                sdh: true,
                ..NameInfo::default()
            }
        );
        assert_eq!(
            parse_name("fre"),
            NameInfo {
                language: Some("fra".into()),
                ..NameInfo::default()
            }
        );
        assert_eq!(
            parse_name("ger"),
            NameInfo {
                language: Some("deu".into()),
                ..NameInfo::default()
            }
        );
        assert_eq!(parse_name("trailer"), NameInfo::default());
    }

    #[test]
    fn discovery_prioritizes_exact_then_language_then_subfolder() {
        let temp = TempDir::new("priority");
        let media = temp.join("Movie.MKV");
        write(&temp.join("Subs/MOVIE.en.srt"), ONE_CUE.as_bytes());
        write(&temp.join("movie.fr.srt"), ONE_CUE.as_bytes());
        let found = discover(&media);
        assert_eq!(found[0].path, temp.join("movie.fr.srt"));
        assert_eq!(found[0].language.as_deref(), Some("fra"));

        write(&temp.join("MOVIE.SRT"), ONE_CUE.as_bytes());
        let found = discover(&media);
        assert_eq!(found[0].path, temp.join("MOVIE.SRT"));
        assert_eq!(found[0].language, None);
        assert_eq!(found[0].format, SubtitleFormat::Srt);
        assert!(found
            .iter()
            .any(|c| c.path == temp.join("Subs/MOVIE.en.srt")));
    }

    #[test]
    fn discovery_is_case_insensitive_and_parses_flags_and_format() {
        let temp = TempDir::new("flags");
        let media = temp.join("ÉPISODE.mkv");
        write(
            &temp.join("épisode.ENG.FORCED.SDH.ASS"),
            b"[Script Info]\r\nTitle: Test\r\n",
        );
        let found = discover(&media);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].language.as_deref(), Some("eng"));
        assert!(found[0].forced && found[0].sdh);
        assert_eq!(found[0].format, SubtitleFormat::Ass);
    }

    #[test]
    fn subfolder_bare_language_files_are_discovered() {
        let temp = TempDir::new("subfolder");
        let media = temp.join("movie.mkv");
        write(&temp.join("Subtitles/English.srt"), ONE_CUE.as_bytes());
        write(&temp.join("Subtitles/notes.txt"), b"ignore me");
        let found = discover(&media);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].language.as_deref(), Some("eng"));
        assert_eq!(found[0].encoding, TextEncoding::Utf8);
    }

    #[test]
    fn duplicates_are_collapsed_by_language_and_flags() {
        let temp = TempDir::new("dedupe");
        let media = temp.join("movie.mkv");
        write(&temp.join("movie.en-US.srt"), ONE_CUE.as_bytes());
        write(&temp.join("Subs/movie.eng.srt"), ONE_CUE.as_bytes());
        write(&temp.join("movie.eng.forced.srt"), ONE_CUE.as_bytes());
        let found = discover(&media);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].language.as_deref(), Some("eng"));
        assert!(!found[0].forced);
        assert!(found[1].forced);
    }

    #[test]
    fn encoding_variants_normalize_newlines_and_keep_explicit_labels() {
        let temp = TempDir::new("encodings");
        let boms = [
            (vec![0xEF, 0xBB, 0xBF], TextEncoding::Utf8Bom),
            (vec![0xFF, 0xFE], TextEncoding::Utf16Le),
            (vec![0xFE, 0xFF], TextEncoding::Utf16Be),
        ];
        for (bom, expected) in boms {
            let path = temp.join(&format!("{}.srt", expected.label()));
            let mut bytes = bom;
            match expected {
                TextEncoding::Utf8Bom => bytes.extend_from_slice(ONE_CUE.as_bytes()),
                TextEncoding::Utf16Le | TextEncoding::Utf16Be => {
                    let little_endian = expected == TextEncoding::Utf16Le;
                    for unit in ONE_CUE.encode_utf16() {
                        bytes.extend_from_slice(&if little_endian {
                            unit.to_le_bytes()
                        } else {
                            unit.to_be_bytes()
                        });
                    }
                }
                _ => unreachable!(),
            }
            write(&path, &bytes);
            let decoded = decode_prefix(&path).unwrap();
            assert_eq!(decoded.encoding, expected);
            assert!(!decoded.text.contains('\r'));
            assert!(decoded.text.contains("00:00:01,000 --> 00:00:02,000\n"));
        }

        let utf8 = temp.join("utf8.srt");
        write(&utf8, ONE_CUE.as_bytes());
        assert_eq!(decode_prefix(&utf8).unwrap().encoding, TextEncoding::Utf8);

        let win = temp.join("win.srt");
        write(
            &win,
            b"1\r\n00:00:01,000 --> 00:00:02,000\r\nCaf\xe9 \x93hi\x94\r\n",
        );
        let decoded = decode_prefix(&win).unwrap();
        assert_eq!(decoded.encoding.label(), "windows-1252");
        assert!(decoded.text.contains("Café “hi”"));
        assert!(!decoded.text.contains('\r'));
    }

    #[test]
    fn corrupt_binary_and_missing_files_are_rejected() {
        let temp = TempDir::new("corrupt");
        let binary = temp.join("binary.srt");
        write(&binary, &[0x00, 0x01, 0x02, 0xFF, 0xFE, 0x10]);
        assert!(decode_prefix(&binary).is_err());

        let utf32 = temp.join("utf32.srt");
        write(&utf32, &[0xFF, 0xFE, 0x00, 0x00, 0x41, 0x00]);
        assert!(decode_prefix(&utf32).is_err());

        let bad_utf16 = temp.join("bad16.srt");
        write(&bad_utf16, &[0xFF, 0xFE, 0x00, 0xD8]);
        assert!(decode_prefix(&bad_utf16).is_err());

        assert!(decode_prefix(&temp.join("missing.srt")).is_err());

        let media = temp.join("movie.mkv");
        write(&media, b"media");
        write(&temp.join("movie.srt"), &[0, 1, 2]);
        assert!(discover(&media).is_empty());
    }

    #[test]
    fn oversized_and_overlong_files_are_skipped() {
        let temp = TempDir::new("bounds");
        let media = temp.join("movie.mkv");
        write(&media, b"media");

        let huge = temp.join("huge.srt");
        let file = fs::File::create(&huge).unwrap();
        file.set_len(MAX_FILE_BYTES + 1).unwrap();
        drop(file);
        assert!(decode_prefix(&huge).is_err());
        assert!(discover(&media).is_empty());

        fs::remove_file(&huge).unwrap();
        let long = temp.join("long.srt");
        write(&long, &[b'x'; MAX_LINE_CHARS + 1]);
        assert!(decode_prefix(&long).is_err());
        assert!(discover(&media).is_empty());
    }

    #[test]
    fn missing_sidecars_and_unrelated_directories_yield_nothing() {
        let temp = TempDir::new("missing");
        let media = temp.join("movie.mkv");
        assert!(discover(&media).is_empty());
        assert!(discover(&PathBuf::new()).is_empty());

        write(&temp.join("Subs/trailer.srt"), ONE_CUE.as_bytes());
        write(&temp.join("unrelated.ass"), ONE_CUE.as_bytes());
        write(&temp.join("movie.trailer.srt"), ONE_CUE.as_bytes());
        assert!(discover(&media).is_empty());
    }
}

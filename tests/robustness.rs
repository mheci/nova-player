//! Deterministic robustness tests through public APIs only.

use std::fmt::Write as _;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use nova_player::player::{format_time, is_media, title_of, Playlist};
use nova_player::settings::Settings;
use nova_player::subs::{self, Subtitles};
use nova_player::ytdlp::{
    available_qualities, is_supported_url, normalize_url, parse_metadata, parse_resolved_stream,
    Quality, YtInfo,
};
use serde_json::{json, Map, Value};

const WATCHDOG: Duration = Duration::from_secs(5);
const SETTINGS_CHILD: &str = "NOVA_ROBUSTNESS_SETTINGS_APPDATA";
const URL_ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789:/?#[]@%._-+&=;\\ '\"`<>|{}^$\t\r\n\0";

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        loop {
            let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "nova-robustness-{label}-{}-{id}",
                std::process::id()
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("create temp directory: {error}"),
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

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, limit: usize) -> usize {
        (self.next() % limit as u64) as usize
    }

    fn ascii(&mut self, alphabet: &[u8], max_len: usize) -> String {
        let len = self.below(max_len + 1);
        (0..len)
            .map(|_| char::from(alphabet[self.below(alphabet.len())]))
            .collect()
    }
}

fn watchdog<T>(label: &str, work: impl FnOnce() -> T + Send + 'static) -> T {
    let (sender, receiver) = mpsc::channel();
    thread::Builder::new()
        .name(format!("nova-robustness-{label}"))
        .spawn(move || {
            let _ = sender.send(work());
        })
        .expect("spawn robustness worker");
    match receiver.recv_timeout(WATCHDOG) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            panic!("{label} exceeded the {}s watchdog", WATCHDOG.as_secs())
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => panic!("{label} worker panicked"),
    }
}

fn load_bytes(temp: &TempDir, name: &str, bytes: &[u8]) -> Result<Subtitles, String> {
    let path = temp.join(name);
    fs::write(&path, bytes).expect("write subtitle fixture");
    subs::load(&path)
}

fn utf16_with_bom(text: &str, little_endian: bool) -> Vec<u8> {
    let mut bytes = if little_endian {
        vec![0xFF, 0xFE]
    } else {
        vec![0xFE, 0xFF]
    };
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&if little_endian {
            unit.to_le_bytes()
        } else {
            unit.to_be_bytes()
        });
    }
    bytes
}

#[test]
fn subtitle_timestamp_corpus_recovers_without_panicking() {
    watchdog("subtitle timestamps", || {
        let temp = TempDir::new("timestamps");
        let mut rng = Rng(0x51A7_1E5C_0DEAD_001);
        let mut text = String::new();

        for index in 0..128 {
            let timestamp = rng.ascii(b"0123456789:,.+-eEnaifN ", 96);
            writeln!(text, "{timestamp} --> 00:00:02,000").unwrap();
            writeln!(text, "random-{index}\n").unwrap();
            let seconds = index % 50;
            writeln!(
                text,
                "00:00:{seconds:02},000 --> 00:00:{seconds:02},500\nsentinel-{index}\n"
            )
            .unwrap();
        }
        for invalid in [
            "-00:00:01,000 --> 00:00:02,000",
            "00:00:-1,000 --> 00:00:02,000",
            "00:00:NaN --> 00:00:02,000",
            "00:00:inf --> 00:00:02,000",
            "00:00:1e309 --> 00:00:02,000",
            "00:60:00,000 --> 01:00:00,000",
            "00:00:60,000 --> 00:01:01,000",
            "00:00:02,000 --> 00:00:01,000",
            "00:00:01,000 --> 00:00:01,000",
            "00:00:01:02,000 --> 00:00:03,000",
        ] {
            writeln!(text, "{invalid}\ninvalid-body\n").unwrap();
        }

        let subtitles = load_bytes(&temp, "corpus.srt", text.as_bytes()).unwrap();
        assert!(subtitles
            .cues
            .windows(2)
            .all(|pair| pair[0].start <= pair[1].start));
        assert!(subtitles
            .cues
            .iter()
            .all(|cue| { cue.start.is_finite() && cue.end.is_finite() && cue.start < cue.end }));
        assert_eq!(
            subtitles
                .cues
                .iter()
                .filter(|cue| cue.text.starts_with("sentinel-"))
                .count(),
            128
        );
        assert!(!subtitles.cues.iter().any(|cue| cue.text == "invalid-body"));
        for time in [0.0, 0.25, 2.25, 49.25, 100.0] {
            if let Some(active) = subtitles.active(time) {
                assert!(subtitles
                    .cues
                    .iter()
                    .any(|cue| { cue.text == active && cue.start <= time && time < cue.end }));
            }
        }
        for time in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(subtitles.active(time), None);
        }

        let overlap = load_bytes(
            &temp,
            "overlap.srt",
            b"1\n00:00:01,000 --> 00:00:05,000\nlong\n\n2\n00:00:02,000 --> 00:00:03,000\nshort\n\n3\n00:00:02,000 --> 00:00:03,000\nshort\n",
        )
        .unwrap();
        assert_eq!(overlap.cues.len(), 2);
        assert_eq!(overlap.active(1.5), Some("long"));
        assert_eq!(overlap.active(2.5), Some("short"));
        assert_eq!(overlap.active(3.5), Some("long"));
        assert_eq!(overlap.active(5.0), None);
    });
}

#[test]
fn subtitle_encodings_boms_markup_and_invalid_units_are_safe() {
    watchdog("subtitle encodings", || {
        let temp = TempDir::new("encodings");
        let markup = b"\xEF\xBB\xBFWEBVTT\r\n\r\n00:01.000 --> 00:02.000 align:center\r\n<v Alice><i>Hi</i></v> &amp; &lt;x&gt; &#x1F600;\\Nnext\r\n";
        let subtitles = load_bytes(&temp, "markup.vtt", markup).unwrap();
        assert_eq!(subtitles.cues.len(), 1);
        assert_eq!(subtitles.cues[0].text, "Hi & <x> 😀\nnext");

        let plain = "WEBVTT\r\n\r\n00:01.000 --> 00:02.000\r\nHello\r\n";
        for little_endian in [true, false] {
            let bytes = utf16_with_bom(plain, little_endian);
            let subtitles = load_bytes(&temp, "utf16.vtt", &bytes).unwrap();
            assert_eq!(subtitles.cues.len(), 1);
            assert_eq!(subtitles.cues[0].text, "Hello");
        }

        let mut invalid_utf8 = b"00:00:01,000 --> 00:00:02,000\nbad".to_vec();
        invalid_utf8.extend_from_slice(&[0xFF, 0xC0, 0x80]);
        invalid_utf8.extend_from_slice(b"\n\n00:00:03,000 --> 00:00:04,000\ntail\n");
        let subtitles = load_bytes(&temp, "invalid-utf8.srt", &invalid_utf8).unwrap();
        assert_eq!(subtitles.cues.len(), 2);
        assert!(subtitles.cues[0].text.contains('\u{FFFD}'));
        assert_eq!(subtitles.cues[1].text, "tail");

        let mut invalid_utf16 = utf16_with_bom("00:00:01,000 --> 00:00:02,000\nbad", true);
        invalid_utf16.extend_from_slice(&0xD800u16.to_le_bytes());
        invalid_utf16.extend(
            "\n\n00:00:03,000 --> 00:00:04,000\ntail\n"
                .encode_utf16()
                .flat_map(u16::to_le_bytes),
        );
        invalid_utf16.push(b'x');
        let subtitles = load_bytes(&temp, "invalid-utf16.srt", &invalid_utf16).unwrap();
        assert_eq!(subtitles.cues.len(), 2);
        assert!(subtitles.cues[0].text.contains('\u{FFFD}'));
        assert!(subtitles.cues[1].text.starts_with("tail"));
        assert!(subtitles.cues[1].text.contains('\u{FFFD}'));

        let error = load_bytes(&temp, "no-cues.srt", b"\xFF\xFE\x00\xD8\x00").unwrap_err();
        assert!(error.contains("no valid subtitle cues"));
    });
}

#[test]
fn subtitle_large_inputs_stay_bounded_and_searchable() {
    watchdog("large subtitles", || {
        let temp = TempDir::new("large");
        let mut text = String::new();
        for _ in 0..20_000 {
            text.push_str("junk --> not-a-timestamp\n");
        }
        for index in 0..2_000 {
            let end = index + 1;
            writeln!(
                text,
                "00:{:02}:{:02},000 --> 00:{:02}:{:02},000\nline-{index}\n",
                index / 60,
                index % 60,
                end / 60,
                end % 60
            )
            .unwrap();
        }

        let subtitles = load_bytes(&temp, "many-lines.srt", text.as_bytes()).unwrap();
        assert_eq!(subtitles.cues.len(), 2_000);
        assert_eq!(subtitles.cues[0].text, "line-0");
        assert_eq!(subtitles.cues[1_999].text, "line-1999");
        assert_eq!(subtitles.active(1_000.5), Some("line-1000"));
        assert_eq!(subtitles.active(2_000.0), None);

        let oversized = temp.join("oversized.srt");
        let file = File::create(&oversized).unwrap();
        file.set_len(20 * 1024 * 1024 + 1).unwrap();
        drop(file);
        let error = subs::load(&oversized).unwrap_err();
        assert!(error.contains("too large") && error.contains("20 MiB"));
    });
}

#[test]
fn ytdlp_url_validation_survives_a_seeded_corpus() {
    watchdog("yt-dlp URLs", || {
        for accepted in [
            " \n\thttps://example.com/watch?v=a&b=c\r\n",
            "HTTPS://example.com./media",
            "http://[2001:db8::1]:65535/media",
            "https://localhost/media",
        ] {
            assert!(is_supported_url(accepted), "should accept {accepted:?}");
        }
        for rejected in [
            "",
            "video.mp4",
            r"C:\media\video.mp4",
            "file:///tmp/video.mp4",
            "https://user:password@example.com/video",
            "https://example.com:65536/video",
            "https://[not-ipv6]/video",
            "https://example.com/a b",
            "https://example.com/a\0b",
            "https://example.com/watch && calc.exe",
            &format!("https://example.com/{}", "x".repeat(16 * 1024)),
            &format!("https://{}.com/video", "x".repeat(64)),
        ] {
            assert!(!is_supported_url(rejected), "should reject {rejected:?}");
        }

        let mut rng = Rng(0x7574_646C_7000_0002);
        let prefixes = [
            "",
            "https://",
            "HTTPS://",
            "http://",
            "ftp://",
            "http://user@",
            "http://[",
            "https://example.com/",
        ];
        for index in 0..256 {
            let input = format!(
                "{}{}",
                prefixes[rng.below(prefixes.len())],
                rng.ascii(URL_ALPHABET, 160)
            );
            let normalized = normalize_url(&input);
            assert_eq!(
                is_supported_url(&input),
                normalized.is_ok(),
                "URL case {index}: {input:?}"
            );
            if let Ok(url) = normalized {
                assert_eq!(url, input.trim());
                assert!(url.len() <= 16 * 1024);
                assert!(!url.chars().any(char::is_control));
                assert!(!url.chars().any(char::is_whitespace));
                let scheme = url.split_once("://").unwrap().0;
                assert!(
                    scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
                );
                assert!(
                    !url.contains(['\\', '\'', '"', '`', '<', '>', '|', '{', '}', '^', ';', '$'])
                );
            }
        }

        let error = normalize_url("https://user:password@example.com/secret").unwrap_err();
        assert!(!error.contains("password") && !error.contains("secret"));
    });
}

fn assert_headers(headers: &Option<Vec<(String, String)>>) {
    if let Some(headers) = headers {
        assert!(headers.len() <= 32);
        let mut total = 0usize;
        for (name, value) in headers {
            assert!(!name.is_empty() && name.len() <= 128);
            assert!(value.len() <= 4_096);
            assert!(!value.chars().any(char::is_control));
            assert_eq!(value, value.trim());
            total = total.saturating_add(name.len()).saturating_add(value.len());
        }
        assert!(total <= 64 * 1024);
    }
}

fn assert_metadata_invariants(info: &YtInfo) {
    assert!(info.title.chars().count() <= 512);
    assert!(!info
        .title
        .chars()
        .any(|ch| ch.is_control() || matches!(ch as u32, 0x202A..=0x202E | 0x2066..=0x2069)));
    if let Some(uploader) = &info.uploader {
        assert!(uploader.chars().count() <= 512);
        assert!(!uploader.chars().any(char::is_control));
    }
    assert!(info
        .duration_secs
        .is_none_or(|duration| duration.is_finite() && duration >= 0.0));
    assert!(info.webpage_url.as_deref().is_none_or(is_supported_url));
    assert!(info.thumbnail.as_deref().is_none_or(is_supported_url));
    assert_headers(&info.http_headers);
    for format in &info.formats {
        assert!(!format.format_id.is_empty() && format.format_id.len() <= 128);
        assert!(format
            .format_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')));
        assert!(is_supported_url(&format.url));
        assert!(format
            .height
            .is_none_or(|height| (1..=16_384).contains(&height)));
        assert!(format
            .width
            .is_none_or(|width| (1..=65_535).contains(&width)));
        assert!(format
            .tbr
            .is_none_or(|number| number.is_finite() && number >= 0.0));
        assert!(format
            .fps
            .is_none_or(|number| number.is_finite() && number >= 0.0));
        assert_eq!(format.is_audio_only, format.has_audio && !format.has_video);
        assert_headers(&format.http_headers);
    }
}

#[test]
fn ytdlp_metadata_parser_survives_hostile_json_strings_headers_and_formats() {
    watchdog("yt-dlp metadata", || {
        let mut rng = Rng(0x4D4554_4100_0000_03);
        for _ in 0..192 {
            let input = rng.ascii(b"{}[],:\"\\ truefalsenull0123456789.eE+-\n\t", 256);
            if let Ok(info) = parse_metadata(&input) {
                assert_metadata_invariants(&info);
            }
        }

        for index in 0..64 {
            let hostile = rng.ascii(b"abc XYZ012\n\r\t\xE2\x80\xAE\xE2\x81\xA6&<>\\\"", 160);
            let format_id = match rng.below(5) {
                0 => format!("valid-{index}"),
                1 => "bad/id".to_owned(),
                2 => String::new(),
                3 => "line\nbreak".to_owned(),
                _ => "x".repeat(129),
            };
            let url = match rng.below(4) {
                0 => format!("https://media.example.com/{index}.mp4"),
                1 => "file:///tmp/media.mp4".to_owned(),
                2 => "https://media.example.com/a b".to_owned(),
                _ => "https://user:password@media.example.com/secret".to_owned(),
            };
            let headers = match rng.below(4) {
                0 => json!({"X-Test": "ok", "Cookie": "session=secret"}),
                1 => json!({"Bad Name": "secret"}),
                2 => json!({"X-Test": "line\r\nInjected: yes"}),
                _ => Value::Null,
            };
            let duration = [
                json!(12.5),
                json!(-1),
                json!("12"),
                Value::Null,
                json!(f64::MAX),
            ][rng.below(5)]
            .clone();
            let height = [
                json!(0),
                json!(1080),
                json!(16_385),
                json!(u64::MAX),
                json!("1080"),
            ][rng.below(5)]
            .clone();
            let metadata = json!({
                "title": hostile,
                "uploader": hostile,
                "duration": duration,
                "is_live": rng.below(2) == 0,
                "webpage_url": url,
                "thumbnail": "https://example.com/thumb.jpg",
                "http_headers": headers,
                "formats": [{
                    "format_id": format_id,
                    "url": url,
                    "protocol": ["https", "http_dash_segments", "unknown", "line\nbreak"][rng.below(4)],
                    "vcodec": ["h264", "none", "", 7][rng.below(4)],
                    "acodec": ["aac", "none", "", 7][rng.below(4)],
                    "ext": ["mp4", "", "x".repeat(129)][rng.below(3)],
                    "height": height,
                    "width": 1920,
                    "filesize": u64::MAX,
                    "tbr": [0.0, 1.5, -1.0, "fast"][rng.below(4)],
                    "fps": [30.0, -1.0, f64::MAX, "fast"][rng.below(4)],
                    "http_headers": {"X-Format": "value"}
                }],
                "requested_formats": [null, 7, {"format_id": "requested", "url": "https://media.example.com/requested"}]
            });
            if let Ok(info) = parse_metadata(&metadata.to_string()) {
                assert_metadata_invariants(&info);
            }
        }

        let deep = format!("{}0{}", "[".repeat(256), "]".repeat(256));
        assert!(parse_metadata(&deep).is_err());
        let long_title =
            parse_metadata(&json!({"title": " \u{202e}x ".repeat(20_000)}).to_string()).unwrap();
        let title_len = long_title.title.chars().count();
        assert!(
            title_len <= 512,
            "sanitized title has {title_len} characters"
        );

        let mut too_many = Map::new();
        for index in 0..33 {
            too_many.insert(format!("X-Header-{index}"), json!("secret"));
        }
        let error = parse_metadata(&json!({"http_headers": too_many}).to_string()).unwrap_err();
        assert!(error.contains("invalid HTTP headers") && !error.contains("secret"));
    });
}

#[test]
fn ytdlp_stream_parser_rejects_hostile_output_without_concatenating_urls() {
    watchdog("yt-dlp streams", || {
        let info = parse_metadata(
            &json!({
                "title": "Stream",
                "formats": [{
                    "format_id": "prog720",
                    "url": "https://media.example.com/video.mp4",
                    "protocol": "https",
                    "vcodec": "h264",
                    "acodec": "aac",
                    "ext": "mp4",
                    "height": 720,
                    "http_headers": {"X-Test": "value"}
                }]
            })
            .to_string(),
        )
        .unwrap();
        let choices =
            available_qualities(&info, nova_player::settings::BackendKind::Native).unwrap();
        let selected = choices
            .into_iter()
            .find(|choice| choice.quality == Quality::P720)
            .unwrap();

        let mut rng = Rng(0x5354_5245_414D_0004);
        let prefixes = [
            "",
            "https://media.example.com/",
            "HTTPS://media.example.com/",
            "file:///tmp/",
            "https://media.example.com/\n",
        ];
        for _ in 0..128 {
            let output = format!(
                "{}{}",
                prefixes[rng.below(prefixes.len())],
                rng.ascii(URL_ALPHABET, 192)
            );
            if let Ok(stream) = parse_resolved_stream(&output, &selected) {
                assert!(is_supported_url(&stream.url));
                assert_eq!(stream.http_headers, selected.http_headers);
                assert_eq!(stream.format_id, "prog720");
                assert_eq!(stream.height, Some(720));
            }
        }

        let multiple = parse_resolved_stream(
            "https://media.example.com/video\nhttps://media.example.com/audio\n",
            &selected,
        )
        .unwrap_err();
        assert!(multiple.contains("multiple URLs") && multiple.contains("never concatenated"));
        assert!(parse_resolved_stream(" \n", &selected).is_err());
        assert!(parse_resolved_stream("file:///tmp/video.mp4", &selected).is_err());
    });
}

#[test]
fn settings_load_handles_corruption_in_an_isolated_appdata() {
    if let Some(appdata) = std::env::var_os(SETTINGS_CHILD) {
        let appdata = PathBuf::from(appdata);
        assert_eq!(
            Settings::path(),
            appdata.join("nova-player").join("settings.json")
        );
        let directory = appdata.join("nova-player");
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("settings.json");
        let backup = directory.join("settings.json.bad");

        let corrupt: &[&[u8]] = &[
            b"{\"volume\":0.25",
            b"{\"volume\":\"loud\",\"backend\":17}",
            b"not json",
        ];
        for bytes in corrupt {
            fs::write(&path, bytes).unwrap();
            assert_eq!(Settings::load(), Settings::default());
            assert_eq!(fs::read(&path).unwrap(), *bytes);
            assert_eq!(fs::read(&backup).unwrap(), *bytes);
            fs::remove_file(&path).unwrap();
            fs::remove_file(&backup).unwrap();
        }

        let invalid_utf8 = [0xFF, 0xFE, 0x00];
        fs::write(&path, invalid_utf8).unwrap();
        assert_eq!(Settings::load(), Settings::default());
        assert_eq!(fs::read(&path).unwrap(), invalid_utf8);
        fs::remove_file(&path).unwrap();

        fs::write(
            &path,
            br#"{"volume":0.25,"subtitles":false,"unknown":{"nested":true}}"#,
        )
        .unwrap();
        let settings = Settings::load();
        assert_eq!(settings.volume, 0.25);
        assert!(!settings.subtitles);
        assert_eq!(settings.speed, Settings::default().speed);
        fs::remove_file(&path).unwrap();
        assert_eq!(Settings::load(), Settings::default());
        return;
    }

    let temp = TempDir::new("settings");
    let appdata = temp.join("appdata");
    let executable = std::env::current_exe().unwrap();
    let output = watchdog("settings child", move || {
        Command::new(executable)
            .args([
                "--exact",
                "settings_load_handles_corruption_in_an_isolated_appdata",
                "--nocapture",
            ])
            .env(SETTINGS_CHILD, &appdata)
            .env("APPDATA", &appdata)
            .output()
            .expect("run isolated settings test")
    });
    assert!(
        output.status.success(),
        "settings child failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn playlist_weird_paths_navigation_and_empty_states_are_safe() {
    watchdog("playlist", || {
        let temp = TempDir::new("playlist");
        let dash = temp.join("-leading dash.mp4");
        let spaces = temp.join("with spaces.mp4");
        let unicode = temp.join("视频 🎬.mp4");
        let upper = temp.join("UPPER.MP4");
        for path in [&dash, &spaces, &unicode, &upper] {
            fs::write(path, b"media").unwrap();
        }
        let long = PathBuf::from(format!("{}.mp4", "x".repeat(4_096)));
        let missing = temp.join("missing.mp4");
        let mut playlist = Playlist::default();

        assert_eq!(playlist.current(), None);
        assert_eq!(playlist.next_index(), None);
        assert_eq!(playlist.prev_index(), None);
        assert_eq!(playlist.remove(0), None);
        for path in [&dash, &spaces, &unicode, &upper, &long, &missing] {
            playlist.add(path.clone());
        }
        assert_eq!(playlist.items.len(), 6);
        #[cfg(windows)]
        {
            playlist.add(temp.join("upper.mp4"));
            assert_eq!(playlist.items.len(), 6);
        }

        assert!(is_media(&dash) && is_media(&unicode) && is_media(&long));
        assert_eq!(title_of(&dash), "-leading dash");
        assert_eq!(title_of(&unicode), "视频 🎬");
        assert_eq!(title_of(&long).len(), 4_096);
        assert_eq!(format_time(f64::NAN), "--:--");

        assert_eq!(playlist.next_index(), Some(1));
        assert_eq!(playlist.prev_index(), Some(3));
        playlist.index = 3;
        assert_eq!(playlist.next_index(), Some(0));
        assert_eq!(playlist.prev_index(), Some(2));
        playlist.index = usize::MAX;
        assert_eq!(playlist.current(), None);
        assert_eq!(playlist.next_index(), Some(0));

        assert_eq!(playlist.remove(usize::MAX), None);
        assert_eq!(playlist.items.len(), 6);
        playlist.index = 5;
        assert_eq!(playlist.remove(1), Some(spaces));
        assert_eq!(playlist.current(), Some(&missing));
        assert_eq!(playlist.remove(4), Some(missing));
        assert_eq!(playlist.current(), Some(&long));
        assert_eq!(playlist.remove(3), Some(long));
        assert_eq!(playlist.current(), Some(&upper));
        assert_eq!(playlist.remove(2), Some(upper));
        assert_eq!(playlist.current(), Some(&unicode));
        assert_eq!(playlist.remove(1), Some(unicode));
        assert_eq!(playlist.current(), Some(&dash));
        assert_eq!(playlist.next_index(), None);
        assert_eq!(playlist.prev_index(), None);
        assert_eq!(playlist.remove(0), Some(dash));
        assert_eq!(playlist.current(), None);
        assert_eq!(playlist.next_index(), None);
        assert_eq!(playlist.prev_index(), None);

        playlist.add(Path::new("only-missing.mp4").to_owned());
        assert_eq!(playlist.next_index(), None);
        assert_eq!(playlist.prev_index(), None);
        playlist.retain_current(Path::new("not-present.mp4"));
        assert_eq!(playlist.index, 0);
        assert_eq!(format_time(-1.0), "--:--");
    });
}

//! Deterministic, dependency-free input generator shared by parser fuzz tests.
//! Every case is reproducible from its seed; no external fuzzer or network.
#![allow(dead_code)]

/// Seeds covering every `PATTERNS` index (`0..16`) plus boundary bit-patterns.
pub const SEEDS: &[u64] = &[
    0,
    1,
    2,
    3,
    4,
    5,
    6,
    7,
    8,
    9,
    10,
    11,
    12,
    13,
    14,
    15,
    31,
    127,
    255,
    256,
    0xffff,
    0xdead_beef,
    0x7fff_ffff_ffff_ffff,
    u64::MAX,
];

/// Structural seeds that reach branches uniform random bytes rarely hit.
pub const PATTERNS: &[&[u8]] = &[
    b"",
    b"\x00\x00\x01",
    b"\x00\x00\x00\x01",
    b"\x01\x42\x00\x1e\xff\xe1",
    b"\x1a\x45\xdf\xa3",
    b"\x00\x00\x00\x14ftypisom\x00\x00\x02\x00isom",
    b"\xef\xbb\xbf1\r\n00:00:01,000 --> 00:00:02,000\r\nHi\r\n",
    b"1\n00:00:01,000 --> 00:00:02,500\nHello world\n\n",
    b"[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\b1}x\n",
    b"bytes 0-9/10",
    b"bytes */10",
    b"0:00:00.000",
    b"http://example.com/video.mp4",
    b"https://example.com/path/clip.mkv?token=1",
    b"/redirect/next/segment.mp4",
    b"\xc3\xa9\xe6\x97\xa5\xf0\x9f\x98\x80",
];

/// UTF-8 safe fragments, biased towards parser delimiters.
const FRAGMENTS: &[&[u8]] = &[
    b"\x00",
    b"\xff",
    b"0",
    b"1",
    b"9",
    b":",
    b",",
    b".",
    b"-",
    b"/",
    b"-->",
    b"{",
    b"}",
    b"\\",
    b"\n",
    b"\r",
    b" ",
    b"&H",
    b"1c",
    b"bytes ",
    b"*/",
    b"http://",
    b"https://",
    b"?",
    b"#",
    b"@",
    b"[",
    b"]",
    b"\xc3\xa9",
    b"\xe6\x97\xa5",
    b"\xf0\x9f\x98\x80",
];

struct Xorshift(u64);

impl Xorshift {
    fn next(&mut self) -> u64 {
        let mut x = self.0 | 1;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

/// Returns `true` when `SEEDS` covers every entry in `PATTERNS` under modulo selection.
pub fn seeds_cover_all_patterns() -> bool {
    (0..PATTERNS.len()).all(|idx| {
        SEEDS
            .iter()
            .any(|&seed| (seed as usize) % PATTERNS.len() == idx)
    })
}

/// A structural seed followed by delimiter-biased bytes, truncated to `len`.
pub fn bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut out = PATTERNS[(seed as usize) % PATTERNS.len()].to_vec();
    let mut rng = Xorshift(seed.wrapping_add(0x9e37_79b9_7f4a_7c15));
    while out.len() < len {
        out.extend_from_slice(FRAGMENTS[(rng.next() as usize) % FRAGMENTS.len()]);
    }
    out.truncate(len);
    out
}

/// Uniform bytes for binary parsers (NAL length fields, container headers).
pub fn raw(seed: u64, len: usize) -> Vec<u8> {
    let mut rng = Xorshift(seed.wrapping_add(0x9e37_79b9_7f4a_7c15));
    (0..len).map(|_| rng.next() as u8).collect()
}

/// Same corpus as `bytes`, as a valid UTF-8 string (lossy for cut-off seeds).
pub fn text(seed: u64, len: usize) -> String {
    String::from_utf8_lossy(&bytes(seed, len)).into_owned()
}

/// Input sizes from empty to 1 KiB, including exact structural-seed lengths so
/// unpadded valid inputs as well as truncated and suffix-mutated variants run.
pub const LENGTHS: &[usize] = &[
    0, 1, 2, 3, 4, 5, 7, 10, 12, 16, 26, 28, 41, 45, 64, 146, 256, 1024,
];

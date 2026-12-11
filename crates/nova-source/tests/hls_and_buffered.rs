//! Integration tests for pure-Rust HLS (`.m3u8`) parsing, variant selection,
//! URL redaction, loopback HTTP `HlsSegmentSource`, and bounded-memory
//! `BufferedByteSource` caching/eviction/read-ahead.

mod support;

use nova_source::{
    parse_playlist, select_best_variant, BufferedByteSource, BufferedConfig, ByteSource,
    HlsByteRange, HlsConfig, HlsPlaylist, HlsPlaylistType, HlsSegmentFetcher, HlsSegmentSource,
    SourceError,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use support::{range_from_request, Response, Server};

struct MemorySource {
    data: Vec<u8>,
    reads: AtomicU64,
    finalized: AtomicBool,
}

impl MemorySource {
    fn new(data: Vec<u8>) -> Self {
        Self {
            data,
            reads: AtomicU64::new(0),
            finalized: AtomicBool::new(true),
        }
    }

    fn read_count(&self) -> u64 {
        self.reads.load(Ordering::SeqCst)
    }
}

impl ByteSource for MemorySource {
    fn len(&self) -> Option<u64> {
        if self.finalized.load(Ordering::SeqCst) {
            Some(self.data.len() as u64)
        } else {
            None
        }
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, SourceError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let start = usize::try_from(offset).map_err(|_| SourceError::OffsetOverflow)?;
        if start >= self.data.len() || buf.is_empty() {
            return Ok(0);
        }
        let n = (self.data.len() - start).min(buf.len());
        buf[..n].copy_from_slice(&self.data[start..start + n]);
        Ok(n)
    }

    fn is_finalized(&self) -> bool {
        self.finalized.load(Ordering::SeqCst)
    }
}

struct MapFetcher {
    segments: HashMap<String, Arc<dyn ByteSource>>,
}

impl HlsSegmentFetcher for MapFetcher {
    fn open_segment(&self, uri: &str) -> Result<Arc<dyn ByteSource>, SourceError> {
        self.segments
            .get(uri)
            .cloned()
            .ok_or(SourceError::HttpStatus(404))
    }
}

fn serve_range(request: &support::Request, body: &[u8]) -> Response {
    if request.method == "HEAD" {
        return Response::new(200)
            .header("Content-Length", body.len())
            .header("Accept-Ranges", "bytes");
    }
    let Some((start, end)) = range_from_request(request, body.len()) else {
        return Response::new(416)
            .header("Content-Range", format!("bytes */{}", body.len()))
            .header("Content-Length", 0);
    };
    let slice = body[start..=end].to_vec();
    Response::new(206)
        .header(
            "Content-Range",
            format!("bytes {start}-{end}/{}", body.len()),
        )
        .header("Content-Length", slice.len())
        .body(slice)
}

#[test]
fn hls_master_playlist_parsing_and_variant_selection() {
    let manifest = "\u{feff}#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-STREAM-INF:BANDWIDTH=800000,AVERAGE-BANDWIDTH=750000,RESOLUTION=640x360,FRAME-RATE=23.976,CODECS=\"avc1.4d401e,mp4a.40.2\",AUDIO=\"aac-main\"\n\
low/index.m3u8?token=LOW_SECRET\n\
#EXT-X-STREAM-INF:BANDWIDTH=2800000,RESOLUTION=1280x720,FRAME-RATE=23.976,CODECS=\"avc1.64001f,mp4a.40.2\"\n\
mid/index.m3u8?token=MID_SECRET\n\
#EXT-X-STREAM-INF:BANDWIDTH=8500000,AVERAGE-BANDWIDTH=7900000,RESOLUTION=1920x1080,FRAME-RATE=23.976,CODECS=\"hvc1.2.4.L120.90,mp4a.40.2\",SUBTITLES=\"subs\"\n\
https://cdn.example.com/hls/high/index.m3u8?token=HIGH_SECRET\n";

    let parsed = parse_playlist(
        manifest,
        Some("https://cdn.example.com/hls/master.m3u8?auth=MASTER_SECRET"),
    )
    .expect("parse master playlist");

    let HlsPlaylist::Master(master) = parsed else {
        panic!("expected master playlist");
    };
    assert_eq!(master.version, Some(7));
    assert_eq!(master.variants.len(), 3);
    assert_eq!(
        master.variants[0].uri,
        "https://cdn.example.com/hls/low/index.m3u8?token=LOW_SECRET"
    );
    assert_eq!(master.variants[0].resolution, Some((640, 360)));
    assert_eq!(
        master.variants[0].codecs.as_deref(),
        Some("avc1.4d401e,mp4a.40.2")
    );
    assert_eq!(master.variants[0].audio_group.as_deref(), Some("aac-main"));
    assert_eq!(master.variants[2].subtitles_group.as_deref(), Some("subs"));

    // Uncapped selects highest bandwidth (1080p).
    let best = master.select_best_variant(None).expect("best variant");
    assert_eq!(best.bandwidth, 8_500_000);
    assert_eq!(best.resolution, Some((1920, 1080)));

    // Bandwidth cap selects 720p.
    let mid = select_best_variant(&master.variants, Some(3_000_000)).expect("capped variant");
    assert_eq!(mid.bandwidth, 2_800_000);
    assert_eq!(mid.resolution, Some((1280, 720)));

    // Height cap selects 720p.
    let capped_h = master
        .select_best_variant_capped(None, Some(720))
        .expect("height capped");
    assert_eq!(capped_h.resolution, Some((1280, 720)));

    // Cap below all variants falls back to lowest bandwidth.
    let fallback = master.select_best_variant(Some(100_000)).expect("fallback");
    assert_eq!(fallback.bandwidth, 800_000);

    // Strict redaction in Debug output.
    for variant in &master.variants {
        let dbg = format!("{variant:?}");
        assert!(!dbg.contains("SECRET"), "leaked token in Debug: {dbg}");
        assert!(!dbg.contains("index.m3u8"), "leaked path in Debug: {dbg}");
        assert_eq!(variant.redacted_uri(), "https://cdn.example.com");
    }
}

#[test]
fn hls_media_playlist_vod_byterange_map_and_live() {
    let vod = "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-TARGETDURATION:6\n\
#EXT-X-MEDIA-SEQUENCE:42\n\
#EXT-X-PLAYLIST-TYPE:VOD\n\
#EXT-X-MAP:URI=\"media.mp4?k=MAP_SECRET\",BYTERANGE=\"128@0\"\n\
#EXTINF:5.5,Intro\n\
#EXT-X-BYTERANGE:1024@128\n\
media.mp4?k=SEG_SECRET\n\
#EXTINF:6.0,\n\
#EXT-X-BYTERANGE:2048\n\
media.mp4?k=SEG_SECRET\n\
#EXT-X-DISCONTINUITY\n\
#EXTINF:4.5,Part 2\n\
seg2.m4s?k=SEG2_SECRET\n\
#EXT-X-ENDLIST\n";

    let HlsPlaylist::Media(media) =
        parse_playlist(vod, Some("https://stream.example.com/v1/list.m3u8")).expect("parse vod")
    else {
        panic!("expected media playlist");
    };
    assert_eq!(media.version, Some(7));
    assert_eq!(media.target_duration, 6);
    assert_eq!(media.media_sequence, 42);
    assert_eq!(media.playlist_type, Some(HlsPlaylistType::Vod));
    assert!(media.is_vod());
    assert!(!media.is_live());
    assert!((media.total_duration() - 16.0).abs() < 1e-6);
    assert_eq!(media.segments.len(), 3);

    assert_eq!(media.segments[0].sequence, 42);
    assert_eq!(media.segments[0].title.as_deref(), Some("Intro"));
    assert_eq!(
        media.segments[0].byte_range,
        Some(HlsByteRange {
            offset: 128,
            length: 1024
        })
    );
    assert_eq!(
        media.segments[0].map.as_ref().and_then(|m| m.byte_range),
        Some(HlsByteRange {
            offset: 0,
            length: 128
        })
    );
    // Implicit continuation byte range starts at 128 + 1024 = 1152.
    assert_eq!(media.segments[1].sequence, 43);
    assert_eq!(
        media.segments[1].byte_range,
        Some(HlsByteRange {
            offset: 1152,
            length: 2048
        })
    );
    assert!(media.segments[2].discontinuity);
    assert_eq!(media.segments[2].sequence, 44);
    assert_eq!(media.segments[2].byte_range, None);

    // Redaction on segments & map.
    let dbg = format!("{media:?}");
    assert!(!dbg.contains("SECRET"), "leaked secret in Debug: {dbg}");
    assert!(!dbg.contains("media.mp4"), "leaked path in Debug: {dbg}");

    // Live playlist (no #EXT-X-ENDLIST).
    let live_manifest = "#EXTM3U\n\
#EXT-X-TARGETDURATION:4\n\
#EXT-X-MEDIA-SEQUENCE:900\n\
#EXTINF:4.0,\n\
chunk_900.ts\n\
#EXTINF:4.0,\n\
chunk_901.ts\n";
    let HlsPlaylist::Media(live) = parse_playlist(
        live_manifest,
        Some("https://live.example.com/ch1/live.m3u8"),
    )
    .expect("parse live") else {
        panic!("expected media playlist");
    };
    assert!(live.is_live());
    assert!(!live.is_vod());

    let mut map: HashMap<String, Arc<dyn ByteSource>> = HashMap::new();
    map.insert(
        "https://live.example.com/ch1/chunk_900.ts".to_owned(),
        Arc::new(MemorySource::new(vec![1u8; 256])),
    );
    map.insert(
        "https://live.example.com/ch1/chunk_901.ts".to_owned(),
        Arc::new(MemorySource::new(vec![2u8; 256])),
    );
    let live_src = HlsSegmentSource::from_fetcher(
        live,
        "https://live.example.com/ch1/live.m3u8?key=LIVE_SECRET",
        Arc::new(MapFetcher { segments: map }),
        HlsConfig::default(),
    )
    .expect("build live source");
    assert!(!live_src.is_finalized());
    assert_eq!(live_src.len(), None);
    assert_eq!(live_src.label(), "https://live.example.com");
    let live_dbg = format!("{live_src:?} | {live_src}");
    assert!(!live_dbg.contains("LIVE_SECRET"));
    assert!(!live_dbg.contains("live.m3u8"));
}

#[test]
fn hls_rejects_malformed_and_insecure_playlists() {
    assert!(matches!(
        parse_playlist("not a playlist", None),
        Err(SourceError::InvalidPlaylist(_))
    ));
    // HTTPS -> HTTP downgrade in segment URI must be rejected.
    let downgrade =
        "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\nhttp://cdn.example.com/seg.ts\n";
    assert!(matches!(
        parse_playlist(downgrade, Some("https://cdn.example.com/master.m3u8")),
        Err(SourceError::RedirectRejected("https downgrade"))
    ));
    // Userinfo in URI must be rejected.
    let userinfo =
        "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\nhttps://user:pass@cdn.example.com/seg.ts\n";
    assert!(parse_playlist(userinfo, Some("https://cdn.example.com/master.m3u8")).is_err());
    // Mixed master & media tags rejected.
    let mixed = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000\nv.m3u8\n#EXTINF:4.0,\ns.ts\n";
    assert!(matches!(
        parse_playlist(mixed, None),
        Err(SourceError::InvalidPlaylist(_))
    ));
}

#[test]
fn hls_segment_source_loopback_http_master_to_byterange_segments() {
    let init_bytes: Vec<u8> = (0..128u8).collect();
    let seg1_bytes: Vec<u8> = (0..300usize).map(|i| ((i * 3) % 251) as u8).collect();
    let seg2_bytes: Vec<u8> = (0..220usize).map(|i| ((i * 7 + 11) % 251) as u8).collect();

    let mut media_file = Vec::new();
    media_file.extend_from_slice(&init_bytes);
    media_file.extend_from_slice(&seg1_bytes);
    media_file.extend_from_slice(&seg2_bytes);
    let expected = media_file.clone();

    let master_body = b"#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=640x360\n\
low.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080\n\
high/media.m3u8?token=VARIANT_SECRET\n"
        .to_vec();

    let media_body = format!(
        "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-TARGETDURATION:4\n\
#EXT-X-MAP:URI=\"track.mp4?auth=TRACK_SECRET\",BYTERANGE=\"{}@0\"\n\
#EXTINF:4.0,\n\
#EXT-X-BYTERANGE:{}@{}\n\
track.mp4?auth=TRACK_SECRET\n\
#EXTINF:4.0,\n\
#EXT-X-BYTERANGE:{}\n\
track.mp4?auth=TRACK_SECRET\n\
#EXT-X-ENDLIST\n",
        init_bytes.len(),
        seg1_bytes.len(),
        init_bytes.len(),
        seg2_bytes.len()
    )
    .into_bytes();

    let served_media = media_file;
    let server = Server::start(move |req| match req.path_only() {
        "/master.m3u8" => Response::new(200)
            .header("Content-Length", master_body.len())
            .body(master_body.clone()),
        "/high/media.m3u8" => Response::new(200)
            .header("Content-Length", media_body.len())
            .body(media_body.clone()),
        "/high/track.mp4" => serve_range(req, &served_media),
        _ => Response::new(404),
    });

    let url = server.url("/master.m3u8?session=TOP_SECRET_QUERY");
    let source = HlsSegmentSource::open(url).expect("open loopback HLS");
    assert!(source.is_finalized());
    assert_eq!(source.len(), Some(expected.len() as u64));
    assert_eq!(source.label(), "http://127.0.0.1");
    assert_eq!(
        source.selected_variant().map(|v| v.bandwidth),
        Some(5_000_000)
    );

    // Verify Debug and Display redact query tokens and paths.
    let rendered = format!("{source:?} || {source}");
    assert!(!rendered.contains("TOP_SECRET_QUERY"));
    assert!(!rendered.contains("VARIANT_SECRET"));
    assert!(!rendered.contains("TRACK_SECRET"));
    assert!(!rendered.contains("master.m3u8"));

    // Read across init -> seg1 -> seg2 boundary in one call.
    let mut full = vec![0u8; expected.len()];
    let n = source.read_at(0, &mut full).expect("read full stream");
    assert_eq!(n, expected.len());
    assert_eq!(full, expected);

    // Random seek straddling seg1 -> seg2 boundary.
    let boundary_offset = (init_bytes.len() + seg1_bytes.len() - 20) as u64;
    let mut cross = [0u8; 50];
    let cn = source
        .read_at(boundary_offset, &mut cross)
        .expect("cross-segment read");
    assert_eq!(cn, 50);
    assert_eq!(
        &cross[..],
        &expected[boundary_offset as usize..boundary_offset as usize + 50]
    );
}

#[test]
fn buffered_byte_source_cache_hits_read_ahead_and_lru_eviction() {
    let data: Vec<u8> = (0..1024usize).map(|i| (i % 251) as u8).collect();
    let mem = Arc::new(MemorySource::new(data.clone()));

    // 64-byte chunks, 192-byte cap (3 chunks max), 0 read-ahead to test exact LRU.
    let buffered = BufferedByteSource::new(
        Arc::clone(&mem) as Arc<dyn ByteSource>,
        BufferedConfig {
            chunk_size: 64,
            max_cache_bytes: 192,
            read_ahead_chunks: 0,
        },
    );

    let mut buf = [0u8; 32];
    // Read chunk 0 -> miss.
    assert_eq!(buffered.read_at(0, &mut buf).unwrap(), 32);
    assert_eq!(&buf[..], &data[0..32]);
    assert_eq!(buffered.stats().misses, 1);
    assert_eq!(buffered.stats().hits, 0);
    assert_eq!(mem.read_count(), 1);

    // Second read inside chunk 0 -> cache hit, no upstream read.
    assert_eq!(buffered.read_at(16, &mut buf).unwrap(), 32);
    assert_eq!(&buf[..], &data[16..48]);
    assert_eq!(buffered.stats().hits, 1);
    assert_eq!(mem.read_count(), 1);

    // Fill cache with chunk 1 and chunk 2 (3 chunks = 192 bytes).
    assert_eq!(buffered.read_at(64, &mut buf).unwrap(), 32);
    assert_eq!(buffered.read_at(128, &mut buf).unwrap(), 32);
    assert_eq!(buffered.stats().cached_chunks, 3);
    assert_eq!(buffered.stats().cached_bytes, 192);
    assert_eq!(buffered.stats().evictions, 0);

    // Touch chunk 0 so chunk 1 becomes least recently used.
    assert_eq!(buffered.read_at(0, &mut buf).unwrap(), 32);
    assert_eq!(buffered.stats().hits, 2);

    // Read chunk 3 -> must evict chunk 1 (LRU), keeping chunks 0, 2, 3.
    assert_eq!(buffered.read_at(192, &mut buf).unwrap(), 32);
    assert_eq!(&buf[..], &data[192..224]);
    let stats = buffered.stats();
    assert_eq!(stats.evictions, 1);
    assert_eq!(stats.cached_bytes, 192);
    assert_eq!(stats.cached_chunks, 3);

    // Chunk 0 must still be a cache hit.
    let reads_before = mem.read_count();
    assert_eq!(buffered.read_at(8, &mut buf).unwrap(), 32);
    assert_eq!(mem.read_count(), reads_before);

    // Chunk 1 was evicted, so reading it causes an upstream miss.
    assert_eq!(buffered.read_at(64, &mut buf).unwrap(), 32);
    assert_eq!(mem.read_count(), reads_before + 1);

    // Cross-chunk read and EOF read.
    let mut span = [0u8; 150];
    assert_eq!(buffered.read_at(500, &mut span).unwrap(), 150);
    assert_eq!(&span[..], &data[500..650]);
    assert_eq!(buffered.read_at(1024, &mut buf).unwrap(), 0);
}

#[test]
fn buffered_byte_source_sequential_read_ahead_coalesces_upstream_reads() {
    let data: Vec<u8> = (0..1024usize).map(|i| (i % 199) as u8).collect();
    let mem = Arc::new(MemorySource::new(data.clone()));

    let buffered = BufferedByteSource::new(
        Arc::clone(&mem) as Arc<dyn ByteSource>,
        BufferedConfig {
            chunk_size: 64,
            max_cache_bytes: 512,
            read_ahead_chunks: 2,
        },
    );

    let mut buf = [0u8; 64];
    // Chunk 0: single chunk fetch (1 upstream read).
    assert_eq!(buffered.read_at(0, &mut buf).unwrap(), 64);
    assert_eq!(&buf[..], &data[0..64]);
    assert_eq!(mem.read_count(), 1);

    // Chunk 1 (sequential after chunk 0): coalesces chunks 1, 2, 3 in 1 upstream read!
    assert_eq!(buffered.read_at(64, &mut buf).unwrap(), 64);
    assert_eq!(&buf[..], &data[64..128]);
    assert_eq!(mem.read_count(), 2);

    // Chunks 2 and 3 are now cache hits with zero extra upstream calls.
    assert_eq!(buffered.read_at(128, &mut buf).unwrap(), 64);
    assert_eq!(&buf[..], &data[128..192]);
    assert_eq!(buffered.read_at(192, &mut buf).unwrap(), 64);
    assert_eq!(&buf[..], &data[192..256]);
    assert_eq!(mem.read_count(), 2);
    assert_eq!(buffered.stats().hits, 2);
}

#[test]
fn buffered_byte_source_does_not_stale_cache_unfinalized_tail() {
    struct Appendable {
        data: Mutex<Vec<u8>>,
        finalized: AtomicBool,
    }
    impl ByteSource for Appendable {
        fn len(&self) -> Option<u64> {
            self.finalized
                .load(Ordering::SeqCst)
                .then(|| self.data.lock().unwrap().len() as u64)
        }
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, SourceError> {
            let guard = self.data.lock().unwrap();
            let start = offset as usize;
            if start >= guard.len() {
                return Ok(0);
            }
            let n = (guard.len() - start).min(buf.len());
            buf[..n].copy_from_slice(&guard[start..start + n]);
            Ok(n)
        }
        fn is_finalized(&self) -> bool {
            self.finalized.load(Ordering::SeqCst)
        }
    }

    let inner = Arc::new(Appendable {
        data: Mutex::new(vec![0xAA; 40]),
        finalized: AtomicBool::new(false),
    });
    let buffered = BufferedByteSource::new(
        Arc::clone(&inner) as Arc<dyn ByteSource>,
        BufferedConfig {
            chunk_size: 64,
            max_cache_bytes: 256,
            read_ahead_chunks: 1,
        },
    );

    let mut buf = [0u8; 64];
    assert_eq!(buffered.read_at(0, &mut buf).unwrap(), 40);
    // Append more bytes to the growing tail; must be visible immediately.
    inner.data.lock().unwrap().extend_from_slice(&[0xBB; 40]);
    assert_eq!(buffered.read_at(0, &mut buf).unwrap(), 64);
    assert_eq!(&buf[..40], &[0xAA; 40]);
    assert_eq!(&buf[40..64], &[0xBB; 24]);
}

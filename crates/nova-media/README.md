# nova-media

Pure-Rust media demux + decode spike for Nova Player.

## Boundary

- No FFmpeg, no mpv, no ffmpeg-sidecar, no C/C++ codec library, no unsafe.
- `#![forbid(unsafe_code)]`.
- This crate is a spike: a small library API plus a `media_probe` binary. It is
  not integrated into the Nova app.

## Stack

- Demux: `symphonia` 0.6.1 (features `all`) — MP4/MKV/WebM.
- Video: `rusty_h264-decoder` 0.17.4 (H.264), `rusty_h265` 0.8.0 (HEVC).
- Audio: `rusty_aac` 2.3.0 (AAC, including 5.1). Symphonia's own AAC decoder is
  stereo-only and rejects the 5.1 test file, so `rusty_aac` is used.

## What is proven

- Demux of real MP4 (H.264/AAC stereo) and MKV (HEVC/AAC 5.1) via symphonia.
- Conversion of length-prefixed (MP4/MKV) NAL units to Annex B, with avcC/hvcC
  parsing and VPS/SPS/PPS injection. The bitstream format is **explicit**:
  `Track::bitstream_format` reports `LengthPrefixed(NalLengthSize)` derived from
  avcC/hvcC, or `AnnexB` for raw streams. Packets are never sniffed to guess the
  format; malformed NAL headers produce a clear bitstream error rather than
  silent corruption (HEVC type 0 / TRAIL_N is accepted, H.264 type 0 is not).
- H.264 and HEVC decode of every video packet with zero decode errors.
- H.264 display order: a bounded reorder buffer (capacity derived from the SPS
  DPB size, capped at 16 frames) sorts decoded pictures by `PicOrderCnt`, splits
  packets containing multiple access units, flushes at each IDR/GOP boundary,
  and drains on `flush()`. Output matches `decode_stream` /
  `decode_stream_threaded_sink` exactly on a synthetic B-frame clip, across a
  duplicated GOP/IDR, and on a 1000-frame slice of the real 720p file. No whole
  GOP or whole file is retained.
- AAC decode including 5.1, with audio frame counts reported by the probe.
- Accurate seek: `MediaFile::seek(seconds)` uses Symphonia `SeekMode::Accurate`,
  discards packets older than the reported `SeekOutcome::actual_seconds`, and
  keeps keyframe-to-target preroll packets so a reset decoder can reconstruct
  the target frame. NaN/negative/out-of-range positions are rejected; seek to 0
  and near-EOF work. `VideoDecoder::reset` / `AudioDecoder::reset` clear DPB,
  POC, reorder and AAC state; callers must invoke them after a seek. Because
  some Symphonia readers cannot seek backwards and Symphonia's MP4 reader can
  lose atom sync at EOF, the demux reader is rebuilt from the source path when
  seeking — the process and decoder engine are not restarted.
- `media_probe --seek N` reports target, actual position, discarded/buffered
  packets, post-seek packet/frame counts and zero pre-seek packets/frames.
- Release throughput, 2026-12-03, `cargo build --release -p nova-media`:
  - Independent verifier baseline: 300.74 fps (720p H.264), 95.71 fps (1080p
    HEVC).
  - Final post-fix probe: 318.27 fps (720p H.264, 1807 frames), 117.30 fps
    (1080p HEVC, 1003 frames), zero demux/decode errors. The old 10.18 / 2.76
    fps figures were debug-build measurements and are obsolete.
  - Floors: 60 fps 720p H.264 / 30 fps 1080p HEVC.

## Error policy

- A recoverable demux error (malformed packet) is counted and skipped; the run
  continues with the next packet. IO, container limits, unsupported features and
  reset-required errors are fatal and abort the run. To avoid spinning on a
  demuxer that repeats the same fault, 64 consecutive demux errors also abort.
- A decode error is counted and the offending packet is skipped; decoding
  continues. `media_probe` reports `demux_errors`, `decode_errors` and their sum
  as `errors`.
- No packet payload, payload hex, or full file path is ever logged. Logs carry
  only packet index, size and codec.

## What is not

- VP9/AV1/Opus and other codecs are out of scope for this PR.
- No rendering, sync, or player integration into Nova; no HDR/tone mapping.
- No hardware acceleration.
- Container edge cases beyond the two test files are not exercised.

## Gaps / named

- `rusty_vp9`, `rusty_av1`, Opus decoding are not wired up.
- HEVC has no explicit display-order reorder buffer: `rusty_h265` handles DPB
  drain, but its frame ordering is not yet cross-checked against a reference.
- The 1000-frame display-order check needs a local test file via
  `NOVA_MEDIA_720P` (and optionally `NOVA_MEDIA_1080P_HEVC`); it is skipped by
  default so `cargo test -p nova-media` stays self-contained.
- Seek preroll is a fixed 16-second window. Containers with GOPs longer than
  that fall back to a scan from zero; very long GOPs therefore seek more
  slowly and report an earlier actual position.
- Packets arrive in decode order: B-frame PTS may step back by a frame or two
  even after a seek. Monotonicity is checked with a small reorder tolerance,
  not as strict PTS ordering. `YuvFrame` does not carry per-frame PTS, so frame
  position is verified via the packets/frames decoded around the target.

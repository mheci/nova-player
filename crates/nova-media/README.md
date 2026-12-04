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
- Multiple audio tracks: `MediaFile::audio_tracks()` exposes language/channels/
  rate and `select_audio_track(id)` switches which track is decoded. The audio
  decoder is reset and buffered audio from the old track is dropped; video and
  seek state are untouched.
- Embedded text subtitles: `extract_subtitles(path)` returns per-track cues as
  `nova_subtitle::Event`s from MP4 mov_text and Matroska SRT/ASS/UTF-8 packets.
  Bitmap subtitle tracks are rejected with `MediaError::Unsupported`. ASS cue
  text keeps the raw Text field (including `{\...}` override blocks) for
  `nova-subtitle`'s renderer; the Text field index comes from the CodecPrivate
  `Format:` line (or the standard Matroska 9-field order), never from the
  block's comma count, so commas and `{\pos(...)}` blocks stay intact.
  Symphonia 0.6.1's isomp4 reader does not surface MP4 language tags; Matroska
  does.
- Per-frame timing: `VideoFrame { pts, duration, width, height, picture }` and
  `AudioBlock { pts, frames, channels, sample_rate, samples }` carry the packet
  PTS through the decoder/reorder path. `MediaFile::next_output()` returns them
  in ascending PTS order with a bounded 32-output lookahead.
- Accurate seek: `MediaFile::seek(seconds)` uses Symphonia `SeekMode::Accurate`,
  resets the owned decoders, decodes from the preroll keyframe to the target,
  and discards every output ending at/before the target. `SeekOutcome`
  `actual_seconds` is the first returned output PTS (target-accurate, not the
  keyframe time); `exact` is false if the exact target was not decodable. AAC
  blocks that straddle the target are trimmed to it instead of being dropped.
  NaN/negative/out-of-range positions are rejected; seek to 0 and near-EOF
  work. Because some Symphonia readers cannot seek backwards and its MP4 reader
  can lose atom sync at EOF, the demux reader is rebuilt from the source path
  on seek — a few-millisecond re-probe, not a process restart.
- `media_probe --seek N` prints target, actual first output PTS, first video and
  audio PTS, preroll frames dropped and zero pre-seek frames.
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
  slowly. A 32-output lookahead buffers decoded frames to emit ascending PTS;
  that costs up to ~40 MB at 1080p.
- HEVC frames are shared `rusty_h265::Picture`s, not copied planes, and HEVC
  display order is still owned by `rusty_h265`; it is not cross-checked against
  an independent reference. Multi-AU packets share one PTS in this spike.

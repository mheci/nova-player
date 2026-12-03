# nova-media

Pure-Rust media demux + decode spike for Nova Player.

## Boundary

- No FFmpeg, no mpv, no ffmpeg-sidecar, no C/C++ codec library, no unsafe.
- `#![forbid(unsafe_code)]`.
- This crate is a spike: a small library API plus a `media_probe` binary. It is
  not integrated into the Nova app.

## Stack

- Demux: `symphonia` 0.6.1 (features `all`) - MP4/MKV/WebM.
- Video: `rusty_h264-decoder` 0.17.4 (H.264), `rusty_h265` 0.8.0 (HEVC).
- Audio: `rusty_aac` 2.3.0 (AAC, including 5.1). Symphonia's own AAC decoder is
  stereo-only and rejects the 5.1 test file, so `rusty_aac` is used.

## What is proven

- Demux of real MP4 (H.264/AAC stereo) and MKV (HEVC/AAC 5.1) via symphonia.
- Conversion of length-prefixed (MP4/MKV) NAL units to Annex B, with avcC/hvcC
  parsing and VPS/SPS/PPS injection.
- H.264 and HEVC decode of every video packet with zero decode errors.
- AAC decode including 5.1, with audio frame counts reported by the probe.

## What is not

- VP9/AV1/Opus and other codecs are out of scope for this PR.
- No rendering, sync, or player integration.
- No hardware acceleration.
- Container edge cases beyond the two test files are not exercised.

## Gaps / named

- `rusty_vp9`, `rusty_av1`, Opus decoding are not wired up.
- MKV Annex B detection is heuristic (length-prefixed vs start-code) and may
  need refinement for exotic muxers.

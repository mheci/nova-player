# nova-e2e fixtures

Both files are generated from FFmpeg's synthetic `lavfi` sources, not from
third-party media. They are released under this repository's MIT license.

- 320x240, 24 fps, 32 s, H.264 High profile + AAC stereo, ~739 KB.
- 320x240, 24 fps, 32 s, HEVC Main profile + AAC stereo, ~438 KB.

The 32 s duration lets the probe exercise `--seek 30`; the tests still play the
first 3 s of each file. Generation commands (FFmpeg 7.x, run from the
repository root):

```text
ffmpeg -y -f lavfi -i "testsrc2=size=320x240:rate=24" \
  -f lavfi -i "sine=frequency=440:sample_rate=48000" -t 32 \
  -c:v libx264 -preset veryfast -crf 40 -pix_fmt yuv420p -profile:v baseline \
  -c:a aac -b:a 32k -ac 2 -movflags +faststart \
  crates/nova-e2e/tests/data/h264_32s.mp4

ffmpeg -y -f lavfi -i "testsrc2=size=320x240:rate=24" \
  -f lavfi -i "sine=frequency=440:sample_rate=48000" -t 32 \
  -c:v libx265 -preset ultrafast -crf 40 -pix_fmt yuv420p \
  -x265-params "info=0:log-level=error" -tag:v hvc1 \
  -c:a aac -b:a 32k -ac 2 -movflags +faststart \
  crates/nova-e2e/tests/data/hevc_32s.mp4
```

The `info=0` option is required: x265 otherwise writes a multi-kilobyte info
SEI into `hvcC`, which Symphonia's MP4 reader rejects above its 1 KB cap.

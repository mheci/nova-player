# nova-url-playback fixtures

`h264_1080p_32s.mp4` is generated from FFmpeg's synthetic `lavfi` sources, not
third-party media, and is released under this repository's MIT license.

- 1920x1080, 24 fps, 32 s H.264 Baseline profile + AAC stereo, ~259 KB.
- The 32 s duration lets the HTTP test seek to 30 s and back to 10 s; the test
  still decodes only the first 3 s.
- `-g 48` puts a keyframe every two seconds so range seeks stay bounded. The
  clip is a static SMPTE pattern, which keeps the fixture small.

Generation command (FFmpeg 9.x, run from the repository root):

```text
ffmpeg -y -t 32 -f lavfi -i "smptebars=size=1920x1080:rate=24" \
  -t 32 -f lavfi -i "sine=frequency=440:sample_rate=48000" \
  -map 0:v:0 -map 1:a:0 \
  -c:v libx264 -preset veryfast -crf 40 -pix_fmt yuv420p -profile:v baseline \
  -g 48 -c:a aac -b:a 32k -ac 2 -movflags +faststart \
  crates/nova-url-playback/tests/data/h264_1080p_32s.mp4
```

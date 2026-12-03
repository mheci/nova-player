# nova-e2e

Headless end-to-end playback probe: `nova-media-playback` decode -> `nova-playback`
clock/video queue -> `nova-render` offscreen RGBA. No window, surface or audio
device is opened; `PlaybackCore::headless` and `NOVA_MUTE=1` are used.

```text
cargo run --release -p nova-e2e --bin e2e_probe -- <file> \
  [--seconds 3] [--refresh 240] [--seek 30] [--seek 10]
```

Every selected frame goes through `video_present_decision` and is rendered on a
dedicated render thread, so GPU submission cannot stall the playback clock. Only
about one frame per second is read back for pixel checks; those readbacks run
after the pacing window, use the cached target path, and validate exact RGBA
length plus opaque alpha. Exact decoded colors are covered by the fixture
first-frame checks and nova-render's color unit tests. The report includes
core/queue counters, media adapter errors, selection intervals, drift and
per-seek first PTS/generation state.

## Tests

```text
cargo test -p nova-e2e
```

Pacing tests are serialized by a static mutex. They require a GPU adapter;
without one they print `SKIP` and pass, and `NOVA_E2E_REQUIRE_GPU=1` makes that
a failure. The pacing assertions are: 3 s at 24 fps -> at least 60 frames
selected, p50 selection interval <= 50 ms, late <= 10% of decoded, drift < 1%;
10 s -> at least 220 selected and drift < 1%. A 1080p H.264 3 s run asserts the
same 3 s gates and exact 1920x1080 RGBA output.

Fixtures are committed 320x240/32 s and 1920x1080/3 s clips in `tests/data`;
see `tests/data/README.md` for generation and licensing.

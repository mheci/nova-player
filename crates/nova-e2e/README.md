# nova-e2e

Headless end-to-end playback probe: `nova-media-playback` decode -> `nova-playback`
clock/video queue -> `nova-render` offscreen RGBA. No window, surface or audio
device is opened; `PlaybackCore::headless` and `NOVA_MUTE=1` are used.

```text
cargo run --release -p nova-e2e --bin e2e_probe -- <file> \
  [--seconds 3] [--refresh 240] [--seek 30] [--seek 10]
```

Every selected frame goes through `video_present_decision` and is rendered. Only
about one frame per second is read back for pixel checks; the rest use the cached
no-readback path. The report includes core/queue counters, media adapter errors,
selection intervals, drift and per-seek first PTS/generation state.

## Tests

```text
cargo test -p nova-e2e
```

Pacing tests require a GPU adapter. Without one they print `SKIP` and pass;
set `NOVA_E2E_REQUIRE_GPU=1` to fail instead of skipping. The pacing assertions
are: 3 s at 24 fps -> at least 60 frames selected, p50 selection interval <= 50
ms, late <= 10% of decoded, drift < 1%; 10 s -> at least 220 selected and drift
< 1%.

Fixtures are the committed 320x240 clips in `tests/data`; see
`tests/data/README.md` for generation and licensing.

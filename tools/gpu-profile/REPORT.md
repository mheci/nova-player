# GPU render path profile (2026-12-03/04)

Harness: `tools/gpu-profile/profile.ps1` + `tools/gpu-profile/phase_probe`.
All numbers below are from actual runs on this machine; raw artifacts are in
`tools/gpu-profile/results/` (gitignored).

## Environment and caveat

- Adapter: NVIDIA GeForce RTX 4060 (Vulkan, driver 621.40).
- Display: `\\.\DISPLAY2`, 2560x1440, **240.000 Hz**; probe window 1920x1080.
  No display-mode, resolution, refresh or HDR change was made.
- Machine: 16 logical CPUs, saturated at ~100% by other agents' parallel
  `cargo check/build` jobs. This inflates interval p99, late/dropped and GPU
  counter peaks. Use p50 and cross-target comparisons, not absolute fps.
- GPU memory is summed across LUIDs reported for the target PID; mpv reported
  only the NVIDIA LUID, Nova probes reported both NVIDIA and a second LUID.

## Measured targets (10 s each)

| target | fps | late | dropped | CPU mean / peak (% of 16) | CPU-s | RSS MB mean / peak | GPU dedicated MB | GPU committed MB | GPU engine util % | acquire p50/p99 ms | submit+present p50/p99 ms |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `render_probe` | 90.24 | 489 | 1804 | 1.517 / 8.645 | 2.266 | 88.07 / 142.28 | 228.96 | 262.96 | 3.183 | 5.860 / 46.547 | 0.663 / 9.601 |
| `gpu_player` | 82.40 | 378 | 1798 | 1.250 / 4.735 | 2.000 | 115.16 / 142.93 | 248.52 | 293.10 | 4.324 | 4.029 / 37.058 | 0.586 / 1.246 |
| `mpv --vo=gpu` (software decode) | 24 (status) | 0 | 0 | 1.052 / 4.182 | 1.719 | 200.40 / 254.92 | 91.70 | 100.75 | 1.401 | n/a | n/a |

`render_probe` interval p50/p99/max: 7.646 / 49.788 / 86.644 ms.
`gpu_player` interval p50/p99/max: 4.818 / 37.946 / 431.221 ms.
mpv's terminal status reported `fps=24 dropped=0`.

## Phase split (headless, same WGSL, offscreen 1920x1080)

| phase probe | upload p50/p99 ms | encode p50/p99 ms | submit p50/p99 ms | submit→done p50/p99 ms | frames | GPU dedicated MB | GPU util % |
|---|---:|---:|---:|---:|---:|---:|---:|
| `--layers 2` (probe path) | 1.473 / 13.138 | 0.168 / 4.565 | 0.158 / 5.391 | 0.683 / 52.551 | 1330 | 201.12 | 12.961 |
| `--layers 1` (player path) | 0.697 / 5.934 | 0.139 / 3.117 | 0.132 / 2.418 | 0.447 / 42.660 | 1721 | 201.25 | 9.790 |
| `--layers 1 --readback` | 0.817 / 17.918 | 0.194 / 4.032 | 0.149 / 4.104 | **25.003 / 237.767** | 203 | n/a | n/a |

The readback run also reported `readback p50/p99 0.045 / 4.808 ms`; the 25 ms
`submit→done` is the synchronous `map_async`/`device.poll` wait, not the copy.
No PresentMon or admin was used; these are CPU-side call timings plus a
submit-to-completion poll, not GPU timestamp queries.

## Ranked bottlenecks

1. **The new GPU player never uploads a decoded frame.** Its own 10 s summary
   says `uploaded 0, worker sent 0, dropped 0, late 0, superseded 0, selected 0,
   decoded 0` while it presented 828 frames. It is presenting the initial 2x2
   placeholder texture, not the video. This dwarfs every render optimization.
   Fix the decode-worker → frame-queue → `latest_due` handoff first.

2. **Frame time is swapchain acquire/vsync wait, not shader submit.**
   `render_probe` acquire p50 5.860 ms versus submit+present p50 0.663 ms;
   `gpu_player` acquire p50 4.029 ms versus submit+present p50 0.586 ms. At
   240 Hz the interval p50 is 4.818–7.646 ms, so the CPU render work is ~12% of
   a frame. Under load acquire p99 spikes to 37–47 ms, producing 378–489 late
   frames and ~1800 dropped refresh slots. Fix scheduling/late-drop behavior
   and reduce contention; do not tune the WGSL shader first.

3. **YUV plane upload is the largest controllable CPU render cost, and the
   GPU memory footprint is high.** Headless upload p50 is 1.473 ms with two
   layers (probe) and 0.697 ms with one layer (player), versus 0.13–0.17 ms
   each for encode and submit. Nova's GPU dedicated memory is 229–249 MB and
   committed 263–293 MB, versus mpv's 92/101 MB, while mpv actually decodes and
   paints 24 fps with lower CPU (1.719 CPU-s) and GPU util (1.401%). Prefer a
   single interleaved NV12/Rg8 upload or persistent mapped staging over three
   separate R8 plane writes, and inspect the second LUID allocation. Do not go
   back to GPU→CPU readback: that path costs 25 ms p50 submit→done.

## What was skipped

No app/render source was changed; no display mode or refresh was changed; no
PresentMon/admin was used. The phase probe is a separate process, so its
upload/shader numbers are an equivalent pipeline, not timestamps inside
`render_probe`/`gpu_player`. GPU timestamp queries require a device feature the
renderer does not request, so `submit→done` is the closest available GPU-time
proxy.

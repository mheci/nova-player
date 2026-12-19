# gpu-profile

Windows-only harness for the Nova GPU render path. It measures a running player
for a fixed window (default 10 s) and reports:

- in-process frame timings printed by the target itself (acquire, submit+present,
  interval p50/p99, late/dropped, achieved fps);
- CPU per process tree (kernel/user CPU-s and % of all logical CPUs);
- GPU process memory (dedicated, committed) and GPU engine utilization;
- RSS and private bytes per process tree;
- a separate headless phase probe for YUV upload vs shader submit/completion.

No admin rights, no PresentMon, no ETW, no display-mode/refresh/HDR changes. The
target creates its own window and owns its present loop. The harness invokes the
target directly (a thread job samples counters alongside it) and reads only
Windows performance counters and the target's stdout.

## Files

- `profile.ps1` — launcher, thread-job samplers, stdout parser and report writer.
- `phase_probe/` — standalone Cargo package using the same
  `crates/nova-render/src/video.wgsl` shader. It has its own `[workspace]` and
  does not touch the main workspace or the render source.
- `results/` — generated JSON/text/stdout/stderr (gitignored).

## Build

```powershell
cargo build -p nova-render --bin render_probe --release
cd tools\gpu-profile\phase_probe; cargo build --release; cd ..\..\..
```

## Run: render_probe

```powershell
& .\tools\gpu-profile\profile.ps1 `
  -Target .\target\release\render_probe.exe -Arguments @('--seconds','10') `
  -ProcessName render_probe -Label render-probe
```

## Run: new GPU player (when its binary is available)

The GPU player lives on `engine/gpu-player`; its release binary is used as-is,
without changing that worktree.

```powershell
ffmpeg -y -v error -stream_loop 3 `
  -i crates\nova-e2e\tests\data\h264_1080p_3s.mp4 -an -c:v libx264 -preset ultrafast `
  -pix_fmt yuv420p -r 24 -t 12 "$env:TEMP\nova_1080p_12s.mp4"

& .\tools\gpu-profile\profile.ps1 `
  -Target 'C:\Users\ash\.local\share\opencode\worktree\5b61db\engine-gpu-player\target\release\gpu_player.exe' `
  -Arguments @("$env:TEMP\nova_1080p_12s.mp4",'--seconds','10','--width','1920','--height','1080','--x','0','--y','0') `
  -ProcessName gpu_player -Label gpu-player
```

## Run: mpv comparison (same 1080p file)

```powershell
& .\tools\gpu-profile\profile.ps1 `
  -Target 'C:\Program Files\MPV Player\mpv.exe' `
  -Arguments @('--no-config','--no-audio','--hwdec=no','--vo=gpu','--length=10',`
              '--term-status-msg=STATUS fps=${estimated-vf-fps} dropped=${frame-drop-count}',`
              "$env:TEMP\nova_1080p_12s.mp4") `
  -ProcessName mpv -Label mpv-gpu
```

## Run: YUV upload / shader / completion split

```powershell
& .\tools\gpu-profile\profile.ps1 `
  -Target .\tools\gpu-profile\phase_probe\target\release\gpu-phase-probe.exe `
  -Arguments @('--seconds','10','--layers','2') `
  -ProcessName gpu-phase-probe -Label phase-layers2

& .\tools\gpu-profile\profile.ps1 `
  -Target .\tools\gpu-profile\phase_probe\target\release\gpu-phase-probe.exe `
  -Arguments @('--seconds','10','--layers','1','--readback') `
  -ProcessName gpu-phase-probe -Label phase-layers1-readback
```

The phase probe is offscreen, so it has no present call. Present/acquire figures
come from `render_probe`/`gpu_player` stdout; `submit->done` includes GPU work
because it waits with `device.poll`. All phase numbers are CPU-side call times,
not GPU timestamp queries.

## Interpreting the numbers

- `cpu_pct_all_cores` is normalized by `NUMBER_OF_PROCESSORS`; on a 16-core
  machine a fully busy single thread reads ~6.25%.
- `gpu_engine_util_pct` is the sum of `GPU Engine` raw counter instances owned by
  the target PID, not a PresentMon frame time. GPU memory is summed across LUIDs.
- The steady window skips the first `WarmupSec` (default 1 s) so device and
  shader creation are not counted as steady-state load.
- `in_process` is copied verbatim from the target stdout; the harness does not
  synthesize frame timings.
- A busy machine (parallel builds) inflates interval p99/late/dropped and
  GPU-counter peaks. Compare p50 submit/acquire first.

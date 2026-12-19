# GPU Compare Benchmark

Repeatable harness for comparing Nova GPU playback (`gpu_player.exe` from `crates/nova-gpu-player`) against system `mpv` on the same local media file and display target.

## Files

- `tools/bench/gpu_compare.ps1` - benchmark harness
- `artifacts/bench/gpu-compare-<timestamp>-<pid>.csv` - stable-schema results
- `artifacts/bench/gpu-compare-<timestamp>-<pid>-summary.csv` - p50 / p95 percentile summary across runs
- `artifacts/bench/gpu-compare-<timestamp>-<pid>-raw-samples.csv` - raw per-tick alive-process samples
- `artifacts/bench/gpu-compare-<timestamp>-<pid>.md` - human-readable Markdown summary
- `artifacts/bench/gpu-compare-<timestamp>-<pid>-*.log` - raw player stdout/stderr

## Requirements

- Windows with PowerShell (`pwsh` or Windows PowerShell 5.1+)
- System `mpv` installed, or pass `-MpvExe`
- Local media file (UNC shares, mapped network drives, and remote URLs are rejected to avoid unintended SMB/network authentication)
- Only one `gpu_compare.ps1` benchmark may run at a time (serialized via `Local\NovaGpuCompareBenchMutex`)
- No display mode/refresh/resolution/HDR changes are made; windows are positioned and clamped within the target display bounds only

## Usage

```powershell
pwsh -NoProfile -File tools/bench/gpu_compare.ps1 `
  -File "D:\movies\The Odyssey 2026 1080p BluRay HEVC x265 5.1 BONE.mkv" `
  -DurationSeconds 10 `
  -DisplayTarget DP-2 `
  -BuildNova
```

Optional parameters:

- `-NovaExe <path>` - explicit Nova GPU player binary (`gpu_player.exe` or `render_probe.exe`). Note: `target/release/nova-player.exe` is the interactive GPUI desktop shell and does not accept headless benchmark CLI flags; build/use `target/release/gpu_player.exe` instead.
- `-MpvExe <path>` - explicit mpv binary.
- `-OutDir <path>` - output directory (default `artifacts/bench`).
- `-WindowWidth` / `-WindowHeight` - window size (default 1280x720, clamped to target screen bounds).
- `-WindowX` / `-WindowY` - window offset on target screen; default is a fresh random offset clamped within screen bounds.
- `-SampleIntervalMs` - sampling interval (default 1000ms, 1 Hz).
- `-SkipNova` / `-SkipMpv` - run only one side (if both are set, emits schema-valid header-only CSVs).
- `-BuildNova` - if `crates/nova-gpu-player` exists and `gpu_player.exe` is missing, run `cargo build --release -p nova-gpu-player --bin gpu_player` before benchmarking.
- `-Runs <n>` - run each player `n` times, alternating order (`mpv -> nova` on odd runs, `nova -> mpv` on even runs).

## Display mapping

- `-DisplayTarget DP-2` maps to the non-primary screen (preferred known coords `x=2560,y=217,1920x1080`, then `\\.\DISPLAY1` if non-primary, then any non-primary). It **never** silently falls back to primary; it throws if DP-2 cannot be resolved safely.
- The harness prints detected screens and the chosen device/rect, clamps window geometry to stay inside that screen, and checks the `SetWindowPos` return value.

## Players

### mpv

Runs system mpv with:

- `--hwdec=d3d11va`
- `--video-sync=display-resample`
- `--interpolation`
- `--no-osc`
- `--quiet`

Plus non-interactive IPC/window control args (`--no-config --idle=yes --force-window=yes --keep-open=yes --pause=no --osd-level=0 --geometry=... --input-ipc-server=...`), loading the local file via IPC `loadfile` and anchoring the sampling window to confirmed playback (`time-pos > 0.5 && core-idle == false`).

mpv metrics are captured via persistent-pipe IPC properties (`time-pos`, `estimated-vf-fps`, `frame-drop-count`, `mistimed-frame-count`, `vo-drop-frame-count`, `decoder-frame-drop-count`, `vo-delayed-frame-count`), merging non-null readings so late exit polls never erase prior stats.

### Nova

Preferred binary: `target/release/gpu_player.exe` (built from `crates/nova-gpu-player`, invoked as `<file> --seconds <N> --width <W> --height <H> --x <X> --y <Y>`), then `target/release/nova-gpu-player.exe`.

Fallback: `target/release/render_probe.exe` with `--seconds <N> --present-mode fifo` (synthetic GPU probe, reported explicitly in `note`).

If no Nova GPU benchmark binary exists and `-BuildNova` is not set, the harness writes a `missing-binary` row for Nova while still recording the mpv baseline.

## Metrics

No fake metrics: unavailable values are left blank and `note` explains why. Memory and 3D engine GPU counter availability are tracked independently so missing engine counters never appear as fake `0%` (and vice versa).

| Column | Source | Notes |
|---|---|---|
| `wall_duration_s` | Stopwatch | Actual run wall time. |
| `samples` | Harness | Number of alive-process samples collected in the playback window. |
| `cpu_avg_pct`, `cpu_max_pct` | Cumulative `Get-Process.CPU` delta across process tree / wall / logical CPUs | Preserves CPU accumulated by short-lived child processes. |
| `working_set_avg_mb`, `working_set_max_mb` | `Get-Process.WorkingSet64` | Process tree sum. |
| `private_avg_mb`, `private_max_mb` | `Get-Process.PrivateMemorySize64` | Process tree sum. |
| `gpu_dedicated_avg_mb`, `gpu_dedicated_max_mb` | `\GPU Process Memory(*)\Dedicated Usage` | Filtered across PID tree; blank if memory counters unavailable. |
| `gpu_committed_avg_mb`, `gpu_committed_max_mb` | `\GPU Process Memory(*)\Total Committed` | Filtered across PID tree; blank if memory counters unavailable. |
| `gpu_engine_3d_avg_pct`, `gpu_engine_3d_max_pct` | `\GPU Engine(*)\Utilization Percentage` (`engtype_3D`) | Filtered across PID tree; blank if engine counters unavailable. |
| `presented_fps` | mpv IPC `estimated-vf-fps`, or `gpu_player` / `render_probe` stdout summary | Blank when not available; reason in note. |
| `dropped_frames` | mpv IPC `frame-drop-count`, or `gpu_player` / `render_probe` summary | Blank when not available; reason in note. |
| `late_frames` | mpv IPC `mistimed-frame-count`, or `gpu_player` / `render_probe` summary | Blank when not available; reason in note. |
| `metrics_source` | Harness | Describes where metrics came from. |
| `status`, `note` | Harness | Run status (`ok`, `failed(exit=...)`, `incomplete(...)`, `no-samples`, `missing-binary`, `error`) and caveats. |
| `run_index` | Harness | 1-based alternating run index. |

## Stable CSV schema

Columns are always emitted in this order and the harness asserts header/row field count equality:

```text
timestamp,player,binary,file,display_target,duration_target_s,wall_duration_s,samples,cpu_avg_pct,cpu_max_pct,working_set_avg_mb,working_set_max_mb,private_avg_mb,private_max_mb,gpu_dedicated_avg_mb,gpu_dedicated_max_mb,gpu_committed_avg_mb,gpu_committed_max_mb,gpu_engine_3d_avg_pct,gpu_engine_3d_max_pct,presented_fps,dropped_frames,late_frames,metrics_source,status,note,run_index
```

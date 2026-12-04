# GPU Compare Benchmark

Repeatable harness for comparing Nova GPU playback against system `mpv` on the same media file and display target.

## Files

- `tools/bench/gpu_compare.ps1` - benchmark harness
- `artifacts/bench/gpu-compare-<timestamp>.csv` - stable-schema results
- `artifacts/bench/gpu-compare-<timestamp>.md` - human-readable summary
- `artifacts/bench/gpu-compare-<timestamp>-*.log` - raw player stdout/stderr

## Requirements

- Windows with PowerShell (`pwsh`)
- System `mpv` installed, or pass `-MpvExe`
- Media file accessible locally
- No display mode/refresh/resolution/HDR changes are made; windows are moved on the target display only

## Usage

```powershell
pwsh -NoProfile -File tools/bench/gpu_compare.ps1 `
  -File "D:\movies\The Odyssey 2026 1080p BluRay HEVC x265 5.1 BONE.mkv" `
  -DurationSeconds 10 `
  -DisplayTarget DP-2
```

Optional parameters:

- `-NovaExe <path>` - explicit Nova binary. Default prefers `target/release/nova-gpu-player.exe`, falls back to `target/release/render_probe.exe`.
- `-MpvExe <path>` - explicit mpv binary.
- `-OutDir <path>` - output directory (default `artifacts/bench`).
- `-WindowWidth` / `-WindowHeight` - window size (default 1280x720).
- `-WindowX` / `-WindowY` - window offset on target screen; default is a fresh random offset.
- `-SampleIntervalMs` - sampling interval (default 1000ms, 1 Hz).
- `-SkipNova` / `-SkipMpv` - run only one side.
- `-BuildNova` - if `crates/nova-gpu-player` exists and the binary is missing, run `cargo build --release -p nova-gpu-player --bin gpu_player` before benchmarking.
- `-Runs <n>` - run each player n times, alternating order (mpv first on odd runs, gpu_player first on even runs).

## Display mapping

- `-DisplayTarget DP-2` maps to the non-primary screen (preferred known coords `x=2560,y=217,1920x1080`, then `\\.\DISPLAY1` if non-primary, then any non-primary). It **never** silently falls back to primary; it throws if DP-2 cannot be resolved safely.
- The harness prints detected screens and the chosen device/rect.

## Players

### mpv

Runs system mpv with required args:

- `--hwdec=auto`
- `--interpolation`
- `--no-osc`
- `--quiet`

The harness also adds non-interactive/run-control args (`--no-config --start=0 --end=<s> --force-window=immediate --keep-open=no --pause=no --input-ipc-server=... --osd-level=0 --geometry=...`). No display settings are changed.

mpv metrics are captured via IPC properties: `estimated-vf-fps`, `frame-drop-count`, `mistimed-frame-count`, `vo-drop-frame-count` (and also reports `decoder-frame-drop-count`, `vo-delayed-frame-count` in note when available). If a value is unavailable, the note includes the reason.

### Nova

Preferred binary: `target/release/nova-gpu-player.exe`, then `target/release/gpu_player.exe` (the persistent-surface binary from `nova-gpu-player`).

Fallback: `target/release/render_probe.exe` with `--seconds <n> --present-mode fifo`. `render_probe` is a synthetic GPU probe (generated YUV frames), not media playback; the harness reports it as fallback and does not treat it as directly comparable to mpv media playback.

If `crates/nova-gpu-player` exists, pass `-BuildNova` to build `gpu_player.exe`. If neither Nova binary exists, the harness runs the mpv baseline (unless `-SkipMpv`) and writes a `missing-binary` row for Nova.

## Metrics

No fake metrics: unavailable values are left blank and the note explains why.

| Column | Source | Notes |
|---|---|---|
| `wall_duration_s` | Stopwatch | Actual run wall time. |
| `samples` | Harness | Number of alive-process samples collected in the 10s playback window. |
| `run_index` | Harness | Alternating run number. |
| `cpu_avg_pct`, `cpu_max_pct` | `Get-Process` CPU seconds delta over process tree / wall / logical CPUs | Process tree includes child processes. |
| `working_set_avg_mb`, `working_set_max_mb` | `Get-Process.WorkingSet64` | Process tree sum. |
| `private_avg_mb`, `private_max_mb` | `Get-Process.PrivateMemorySize64` | Process tree sum. |
| `gpu_dedicated_avg_mb`, `gpu_dedicated_max_mb` | `\GPU Process Memory(*)\Dedicated Usage` | Filtered by PID tree; blank if counters unavailable. |
| `gpu_committed_avg_mb`, `gpu_committed_max_mb` | `\GPU Process Memory(*)\Total Committed` | Filtered by PID tree; blank if counters unavailable. |
| `gpu_engine_3d_avg_pct`, `gpu_engine_3d_max_pct` | `\GPU Engine(*)\Utilization Percentage` (`engtype_3D`) | Filtered by PID tree; blank if counters unavailable. |
| `presented_fps` | mpv IPC `estimated-vf-fps`, or render_probe stdout summary | Blank when not available; reason in note. |
| `dropped_frames` | mpv IPC `frame-drop-count`, or render_probe summary | Blank when not available; reason in note. |
| `late_frames` | mpv IPC `mistimed-frame-count`, or render_probe summary | For mpv this maps to `mistimed-frame-count`; `vo-drop-frame-count` reported in note. |
| `metrics_source` | Harness | Describes where metrics came from. |
| `status`, `note` | Harness | Run status and caveats. |

## Stable CSV schema

Columns are always emitted in this order and the harness asserts header/row field count equality:

```
timestamp,player,binary,file,display_target,duration_target_s,wall_duration_s,samples,cpu_avg_pct,cpu_max_pct,working_set_avg_mb,working_set_max_mb,private_avg_mb,private_max_mb,gpu_dedicated_avg_mb,gpu_dedicated_max_mb,gpu_committed_avg_mb,gpu_committed_max_mb,gpu_engine_3d_avg_pct,gpu_engine_3d_max_pct,presented_fps,dropped_frames,late_frames,metrics_source,status,note
```

## Caveats

- Per-process GPU Performance Counters are refreshed ~2s by a background snapshot job with a timestamp in the raw notes; nvidia-smi overall GPU util/memory is sampled each tick. Values are real samples, not estimates.
- `render_probe` does not decode/play the media file; it only exercises Nova render scheduling/present path.
- `nova-gpu-player` CLI is assumed as `--file <file> --seconds <n>` until the binary exists; adjust the harness if its interface differs.
- If mpv exits before the deadline, the harness records the early exit in `note` and continues sampling until the deadline as requested.

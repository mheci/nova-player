# Nova Engine Architecture

## Goal

Remove mpv from Nova and make a modern, Rust-owned playback engine the only
path, tuned for speed, low memory, and full features. This crate is the pilot:
a pure-Rust, dependency-free core. It does not change app playback behavior.

## Crate map

- `crates/nova-engine`: core traits and state machines (this crate). No codec,
  no FFmpeg, no I/O, no unsafe.
- (planned) `crates/nova-media`: demuxers and decoders behind the codec traits,
  including the FFmpeg compatibility backend and later pure-Rust backends.
- (planned) `crates/nova-render`: wgpu video surface and present loop.
- (planned) app shell: `winit` + `wgpu` + `egui`.

## Data shapes and invariants (before implementation)

### PlaybackClock

```rust
pub struct PlaybackClock {
    origin_wall: Instant,
    origin_media: f64,   // seconds, >= 0
    speed: f64,          // clamped [0.05, 16.0]
    audio_master: bool,
    paused: bool,
}
```

Invariants:
- `at(now)` is monotonic in `now` while unpaused.
- `rebase` preserves paused flag.
- `set_speed` preserves media time at `now`.
- `set_paused(true)` freezes media time; wall time no longer advances it.
- `deadline(pts)` returns `None` for non-finite or out-of-range deltas.
- Audio master: `at()` does not advance by wall time; media time comes from played samples via `set_played_samples`. A clock with no played samples stays at its origin media time.
- Audio master advances from played samples only, never appended samples.

### PresentationScheduler

```rust
pub struct PresentationScheduler {
    origin: Instant,
    refresh_period: Duration,   // clamped to (0, 1s]
    pre_present_lead: Duration,
    late_drop: Duration,
}
pub enum ReleaseAction { Release, WaitUntil(Instant), Drop }
```

Methods:
- `release_at(deadline)` = nearest refresh minus lead (engine may hand frame to renderer)
- `present_at(deadline)` = nearest refresh (renderer may present)

Invariants:
- No thread sleeps; `release_decision(now, deadline)` is pure given inputs.
- `nearest_refresh` snaps to the injected phase origin.
- Drop occurs when `now > present_at(deadline) + late_drop`.
- Wait occurs when `now < release_at(deadline)`.
- Otherwise Release.
- A frame is not presentable before `present_at(deadline)`.

### FrameQueue

```rust
pub struct FrameMeta { pts: f64, byte_len: usize, generation: u64 }
pub enum PushOutcome { Accepted, RejectedFull, RejectedOversize, RejectedStale, RejectedInvalid }
pub struct FrameQueue { max_frames, max_bytes, frames: Vec<FrameMeta>, bytes: usize, generation: u64 }
```

Methods: `clear`, `advance_generation`, `generation`.

Invariants:
- `len() <= max_frames`, `bytes() <= max_bytes` always.
- A frame larger than `max_bytes` is rejected without mutation.
- `push` never grows beyond bounds; backpressure via `RejectedFull`.
- `drop_stale(threshold)` removes frames with `pts < threshold`.
- `select_due(due_pts)` returns the newest frame with `pts <= due_pts`,
  removes it and older frames, and retains future frames.
- No pixel data is stored; only metadata and byte accounting.

### Transport

```rust
pub enum PlaybackState { Loading, Playing, Paused, Seeking, Ended, Failed }
pub enum Command { Load{uri}, Play, Pause, Seek{position_seconds}, SetSpeed(f64), SetVolume(f64), MarkLoaded, MarkSeeked, MarkEnded, MarkFailed{code} }
pub enum Event { StateChanged(PlaybackState), Loaded, SeekRequested(f64), SeekCompleted, SpeedChanged(f64), VolumeChanged(f64), Ended, Failed{code} }
```

Invariants: Failed is sticky until Load; MarkLoaded/MarkSeeked complete transitions and clear seek_target.

State transition table:
- Loading --MarkLoaded--> Playing
- Playing --Seek--> Seeking (seek_paused=false)
- Paused --Seek--> Seeking (seek_paused=true)
- Seeking --Pause--> Paused (seek_paused=true)
- Seeking --Play--> Playing (clears seek_target)
- Seeking/Paused --MarkSeeked { generation }--> Playing or Paused per seek_paused, clears target (only matching generation)
- Playing/Seeking/Paused --MarkEnded--> Ended (clears target)
- Playing/Seeking/Paused --MarkFailed--> Failed (clears target)
- Failed rejects all commands except Load
- Failed --Load--> Loading
- Load resets seek_target and seek_paused.

Invariants:
- Commands return immediately (no blocking, no I/O).
- State transitions are explicit and validated.
- Failed state ignores Play.
- Seek clamps to >= 0 and converts non-finite to 0.

### Codec boundary

```rust
pub trait Demuxer { fn read_packet(&mut self) -> Result<Option<MediaPacket>, CodecError>; }
pub trait Decoder { type Packet; type Frame; fn decode(...); fn flush(...); }
```

No concrete codec or FFmpeg dependency in this crate.

## Codec boundary and pure-Rust H.264/HEVC constraint

A genuinely pure-Rust H.264/HEVC decoder is not available at the quality and
hardware-acceleration level this player needs (`openh264` and `libde265` are
native bindings; `rav1d` is AV1-only; `symphonia` is audio-only). The engine,
renderer, UI, scheduling, and memory management are Rust. Codecs sit behind an
explicit boundary: pure-Rust AV1/audio backends plus a native compatibility
backend for H.264/HEVC until pure-Rust equivalents mature. If zero C/C++ is
required, the supported feature set shrinks to AV1/VP9/audio and current
H.264/HEVC test files will not play.

## Shell decision

New shell is `winit` + `wgpu` + `egui`: explicit present loop, real GPU video
path, no general-purpose UI framework image atlas. Current GPUI shell stays
until the new shell reaches parity, then it is deleted.

## mpv removal phases

1. Pilot: this crate (no app changes).
2. Remove mpv backend, options, scripts, profiles, events, installer tool,
   settings surface, docs, tests. Native engine becomes the only backend.
3. New shell: winit + wgpu + egui; zero-copy video surface; explicit present.
4. Engine integration: native path onto new core; codec traits; FFmpeg
   compatibility backend; hardware frame path.
5. Feature parity and migration: subtitles, HDR, audio, network, resume, PiP,
   library, settings; delete GPUI.
6. Performance and release gates.

## Performance budgets

- 1080p60 with hardware decode: < 150 MB RSS.
- 4K60: < 500 MB RSS.
- No unbounded queues.
- No per-frame texture growth.
- Target: dropped/late frames visible in diagnostics (counters not yet implemented in this crate).
- Target: no per-frame hot-path allocation; recycle buffers; explicit frame ownership. (Transport::handle allocates its event Vec; queue growth is bounded by configured limits.)
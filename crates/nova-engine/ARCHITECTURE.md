# Nova Engine Architecture

## Goal

Remove mpv from Nova and make a modern, Rust-owned playback engine the only
path, tuned for speed, low memory, and full features. This crate is the pilot:
a pure-Rust, dependency-free core. It does not change app playback behavior.

Scope note: the repository `AGENTS.md` still says to preserve the native FFmpeg
and optional mpv backends. The user explicitly directed this program to
supersede that instruction; the roadmap below (mpv removal, new shell) is the
current direction, and `AGENTS.md` is intentionally left unchanged. This
`nova-engine` crate does not touch any backend: no mpv, no `src/**`, no app
playback behavior.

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
    audio_media_base: f64,          // media seconds at the start of the audio epoch
    audio_sample_baseline: u64,     // last accepted played-sample count
    audio_played_samples: u64,
    audio_sample_rate: u32,
    audio_epoch: u64,               // bumped on every media-base change
    audio_epoch_has_report: bool,   // first report of the epoch seen?
}
```

Invariants:
- `at(now)` is monotonic in `now` while unpaused, between media-base changes.
  A `rebase` to a different media base is an intentional jump (seek/load).
- `rebase` preserves paused flag and starts a new audio epoch.
- `set_speed` preserves media time at `now` and does not start an epoch.
- `set_paused(true)` freezes media time; wall time no longer advances it.
- `deadline(pts)` returns `None` for non-finite or out-of-range deltas, including
  deltas that overflow `Instant` on the host.
- Audio master: `at()` does not advance by wall time; media time comes from played samples via `set_played_samples`. A clock with no played samples stays at its origin media time.
- Audio master advances from played samples only, never appended samples.

Audio epoch rule:
- A media-base change (`rebase`) bumps `audio_epoch` and clears
  `audio_epoch_has_report`. The baseline stays at the last count so a
  *continuing* counter is measured from it (48k before rebase, 96k after it,
  means 48k of new samples).
- The **first** `set_played_samples` of a new epoch may legitimately restart the
  counter at 0 (a real seek resets the audio pipeline). Such a decrease is
  accepted as a counter reset and contributes zero media time.
- Once an epoch has a report, any further decrease is a real rewind and is
  rejected; the clock state is unchanged.
- Internal continuous rebases (`set_speed`, `set_paused`,
  `set_played_samples`) snapshot the current count as the baseline and do not
  bump the epoch.

`samples_to_media(samples, rate, speed)` rejects `rate == 0` by returning NaN.
Callers must validate the rate; `PlaybackClock::set_played_samples` rejects
rate 0 before using the helper. Speed is clamped to `[0.05, 16.0]`.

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
- `nearest_refresh` snaps to the injected phase origin. `refresh_period` is
  clamped to `(0, 1s]`, so a requested period above 1s behaves as 1s. Snapping
  is computed in i128 nanoseconds and converted via checked `Duration`
  construction, so inputs beyond u64 nanoseconds still land on a boundary.
  If a boundary is outside the representable `Duration`/`Instant` range,
  `nearest_refresh` returns the input unchanged (documented fallback).
- Drop is checked first: when `now > present_at(deadline) + late_drop` the frame
  is dropped, even if `now < release_at(deadline)`.
- Otherwise WaitUntil(release_at(deadline)) when `now < release_at(deadline)`,
  else Release. `present_decision` mirrors this with `present_at(deadline)`.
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
pub enum Command { Load{uri}, Play, Pause, Seek{position_seconds}, SetSpeed(f64), SetVolume(f64), MarkLoaded, MarkSeeked{generation: u64}, MarkEnded, MarkFailed{code} }
pub enum Event { StateChanged(PlaybackState), Loaded, SeekRequested(f64, u64), SeekCompleted, SpeedChanged(f64), VolumeChanged(f64), Ended, Failed{code} }
```

`SeekRequested(position, generation)` gives an event-only worker the token it
must echo in `MarkSeeked { generation }`. The generation is monotonically
non-decreasing for the life of the `Transport`: it is never reset to zero. A
Seek, a Load (new media epoch), or a MarkEnded/MarkFailed from a non-terminal
state advances it by one via `saturating_add`; at `u64::MAX` it stays there, so
it cannot wrap. A duplicate terminal command returns before the bump and leaves
the generation unchanged. A completion with a stale generation is ignored,
including one from before a Load.

State transition table:
- Loading --MarkLoaded--> Playing (emits Loaded once)
- Loading/Seeking/Paused --MarkLoaded--> emits Loaded once while
  load_pending is set; only Loading changes state (Seeking/Paused stay put)
- Playing --Seek--> Seeking (seek_paused=false)
- Paused --Seek--> Seeking (seek_paused=true)
- Seeking --Pause--> Paused (seek_paused=true)
- Seeking --Play--> Playing (clears seek_target)
- Ended/Failed --MarkLoaded--> ignored (load_pending was cleared)
- Seeking/Paused --MarkSeeked { generation }--> Playing or Paused per seek_paused, clears target (only matching generation)
- Playing/Seeking/Paused --MarkEnded--> Ended (clears target, load_pending and invalidates seeks)
- Playing/Seeking/Paused --MarkFailed--> Failed (clears target, load_pending and invalidates seeks)
- Ended --MarkEnded--> ignored: no events, no state change, no generation bump
- Ended --MarkFailed--> ignored (terminal state is sticky)
- Failed --MarkFailed--> ignored: duplicate is silent, no events or generation bump
- Failed --MarkEnded--> ignored; Failed rejects all commands except Load
- Failed --Load--> Loading
- Load clears seek_target and seek_paused, and advances the seek generation.

Invariants:
- Commands return immediately (no blocking, no I/O).
- State transitions are explicit and validated.
- Failed is sticky until Load; Failed state ignores Play.
- MarkSeeked clears the seek target only on a matching, still-live generation.
- MarkLoaded emits Loaded at most once per Load and cannot fire in Ended/Failed.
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
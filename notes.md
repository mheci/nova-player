# Nova Engine Program

## Goal

Rework Nova to remove the mpv dependency and make a modern, Rust-owned
playback engine the only path, tuned for maximum performance, low memory use,
and full features.

Scope note: the repository `AGENTS.md` still says to preserve the native FFmpeg
and optional mpv backends. The user explicitly directed this program to
supersede that instruction; the roadmap below is the current direction and
`AGENTS.md` is intentionally unchanged. This pilot crate (`nova-engine`) does
not touch any backend, mpv, or app playback behavior. This `notes.md` is
intentionally part of PR #3 as the program's state and evidence file.

## The problem with the current tree

- `src/mpv.rs` plus the mpv option/script/profile/event modules make mpv a
  first-class backend and a bundled runtime tool.
- The native path is a Rust control plane over an FFmpeg sidecar process. It
  works, but the BGRA pipe and the GPUI texture upload are the performance
  ceiling.
- A genuinely pure-Rust H.264/HEVC decoder is not available at the quality and
  hardware-acceleration level this player needs. `openh264` and `libde265` are
  native bindings; `rav1d` is AV1-only; `symphonia` is audio-only. The engine,
  renderer, UI, scheduling and memory management will be Rust. Codecs will sit
  behind a explicit boundary, with pure-Rust AV1/audio backends and a native
  compatibility backend for H.264/HEVC until pure-Rust equivalents mature.

## Decisions

- **No mpv.** Remove the mpv backend and the mpv product surface. The native
  FFmpeg path remains only as a temporary codec/demux compatibility backend.
- **New shell:** `winit` + `wgpu` + `egui` for the new player shell. This gives
  an explicit present loop, a real GPU video path, and no dependency on a
  general-purpose UI framework's image atlas. The current GPUI shell stays
  until the new shell reaches parity, then it is deleted.
- **Codec boundary:** a `nova-engine` core with no codec dependency. Demuxers
  and decoders implement traits in a separate media crate. The first
  implementation wraps the existing FFmpeg compatibility path; a zero-copy
  hardware path and pure-Rust backends follow behind the same traits.
- **Memory:** bounded frame queues by bytes as well as count; no per-frame
  allocations on the hot path; explicit frame ownership; recycle buffers.
- **Pacing:** schedule to the display refresh, not a free-running wall timer.
  The engine owns the presentation timeline; the renderer only presents what
  the timeline says is due.
- **Performance targets:** 1080p60 with hardware decode and <150 MB RSS;
  4K60 with <500 MB RSS; no unbounded queues; no per-frame texture growth;
  dropped/late frames visible in diagnostics.

## Orchestrate checklist

Copied from the matched playbook. A step that cannot be done stays here with a
`skip:` reason.

- [x] Run it with your own tools. Spawn workers with `subagent` and
      `background: true`. Keep the program's state in a `notes.md` file in the
      repo.
- [ ] One owner per PR. The owner is the only writer of its branch and carries
      the PR from build to merge.
- [ ] A fresh worker for each independent task. Its kickoff carries everything
      it needs, including each upstream report it depends on, pasted in full.
- [ ] A sub-coordinator only when one area has many parallel workers. Stop at
      three levels.
- [ ] Fork when new work needs a worker's built state. Message a worker only
      for a follow-up on the same work.
- [ ] Each PR gets a verifier that isn't its author, on a different model when
      one is configured.
- [ ] Start with one unit, then fan the whole safe set. Take the pilot through
      kickoff, owner, verifier, and merge before you fan out.
- [ ] Each kickoff names the evidence that proves the work is done, the goal,
      the paths the worker may and may not write, and the actions it must not
      take.
- [ ] Read the diff or the artifact, not only the worker's summary.
- [ ] Send back work that drifts from scope or grows past what was asked.
- [ ] Check a PR's live state before reporting on it.
- [ ] Stop or replace a worker that stalls or loops. After two retries, drop
      the unit and replan.
- [ ] Ask the user only for a real decision or a blocker.

`skip:` no native todolist tool is exposed in this harness; this file is the
program's task list and state.

## Roles

- Coordinator, auditor, tutor, mentor: the parent session
  (`opencode-go/deepseek-v4.1-flash`).
- Pilot owner: `opencode-go/beam-contributor#max`.
- Pilot verifier: `opencode-go/deepseek-v4.1-flash#max`.
- Later owners: `opencode-go/deepseek-v4.1-flash#max`,
  `opencode-go/beam-contributor#max`,
  `opencode-go/iceman-contributor-free`.
- Every PR gets a verifier on a different model from its author.

## Phases

0. Program setup and decisions (this PR).
1. Pilot: `crates/nova-engine` core with clock, presentation scheduler,
   bounded frame queue, transport state machine, and tests. No app changes.
2. Remove mpv: backend, options, scripts, profiles, events, installer tool,
   settings surface, docs, tests. Native engine becomes the only backend.
3. New shell: `winit` + `wgpu` + `egui`; zero-copy video surface; explicit
   present loop.
4. Engine integration: move the native path onto the new core; codec traits;
   FFmpeg compatibility backend; hardware frame path.
5. Feature parity and migration: subtitles, HDR, audio, network, resume, PiP,
   library, settings; delete GPUI.
6. Performance and release gates.

## Pilot scope

Create the workspace member `crates/nova-engine` and nothing else outside the
root Cargo files. The crate must be pure Rust, dependency-free at runtime, and
must not touch playback behavior yet.

Required pieces:

- `PlaybackClock`: media time from wall time or an audio master, rebase,
  speed, pause.
- `PresentationScheduler`: display refresh period, pre-present lead, nearest
  refresh decision, late drop, and a deterministic `FrameAction`.
- `FrameQueue`: bounded by frame count and bytes; future-frame hold; stale
  drop; newest-due selection; backpressure signal.
- `PlaybackState` / `Command` / `Event`: loading, playing, paused, seeking,
  ended, failed; commands never block the UI.
- `Codec` boundary traits with no concrete decoder.
- Tests for every branch, including bounded memory and late-frame behavior.
- `ARCHITECTURE.md` with the crate map, codec boundary, shell decision, mpv
  removal plan, and performance budgets.

Evidence for the owner:

```text
cargo fmt --all -- --check
cargo test -p nova-engine
cargo clippy -p nova-engine --all-targets -- -D warnings
```

## Open decisions and risks

- Pure-Rust H.264/HEVC is the open constraint. The program will not pretend a
  native codec library is Rust. If the user requires zero C/C++ code, the
  supported feature set must shrink to AV1/VP9/audio and the product cannot
  play the current H.264/HEVC test files.
- The new shell must reach parity before GPUI is deleted.
- The mpv removal is a large, cross-cutting change. It follows the pilot and
  gets its own PRs and verifiers.

## Pilot handoff

- Branch: `engine/core-pilot`.
- Crate: `crates/nova-engine` (pure Rust, no runtime deps, no unsafe).
- Verification: `cargo fmt --all -- --check`, `cargo test -p nova-engine`
  (57 unit + 42 adversarial + 4 targeted = 103 passed; 0 failed; 0 ignored),
  `cargo test -p nova-engine -- --include-ignored` (same totals, 0 ignored),
  `cargo clippy -p nova-engine --all-targets -- -D warnings`,
  `cargo check --all-targets` all green.
- App playback behavior unchanged; mpv untouched.

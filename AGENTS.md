# Nova Player engineering instructions

Nova Player is a Rust 2021 native video player with two front ends:

- Windows: Win32/Mica GPUI host, SMTC and tray integration.
- Linux: native Wayland/X11 GPUI host with MPRIS, XDG portals and the same player
  core.

Keep these rules in mind when reviewing or generating changes:

- Keep platform-specific code behind `#[cfg(windows)]` / `#[cfg(not(windows))]`.
  Shared modules must not call Win32 or Unix-only APIs directly.
- Route every file/folder picker through `src/file_dialogs.rs` (`rfd`), so Windows
  uses native dialogs and Linux uses the XDG desktop portal.
- Preserve the native FFmpeg and optional mpv backends. Do not replace the
  engine or bundle codecs.
- Never log magnet links, tracker URLs, credentials, provider keys or full remote
  URLs. Use the existing redaction helpers.
- Magnet file selection is intentional: after metadata resolves, the user
  chooses which files play and queue. Do not auto-pick a file.
- Playback resume is always explicit. A saved position must pause and ask before
  seeking; startup must ask before restoring a session.
- PiP is a second live-video window. Keep the main player state authoritative;
  PiP controls dispatch through the same transport actions.
- Keep `third_party/stacksafe-macro` and the local `xattr` shim pinned. They
  exist to keep GPUI and Linux archives buildable against current libc.
- Add focused tests for new branches, parsers, security checks and state
  machines. Headless tests must set `NOVA_MUTE=1`.
- Before proposing a change, run `cargo fmt --all -- --check`,
  `cargo check --locked --all-targets`,
  `cargo clippy --locked --all-targets -- -D warnings` and the relevant tests.
- Linux CI runs the focused Wayland tests, the release build and the distro/Nix
  package jobs; Windows CI runs the full suite.

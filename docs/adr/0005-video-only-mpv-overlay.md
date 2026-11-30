# MPV video is a video-only overlay; GPUI owns chrome and input

GPUI hides child HWNDs, so the retained MPV embedding uses a separate owned
top-level window with `WS_EX_TRANSPARENT`/`WS_EX_NOACTIVATE` and
`HTTRANSPARENT` hit-testing. Letting mpv own the full client would replace
Nova’s menu bar, HUD and queue with mpv’s OSC; layering separate GPUI windows
above mpv would multiply focus and z-order failure modes. The overlay will cover
only the video rectangle, mpv input bindings stay disabled, and every command
goes through Nova.

**Status:** accepted

**Consequences:**
- The GPUI layout must reserve the exact video rectangle and reposition the
  overlay on move, resize, DPI change, fullscreen and monitor changes.
- Menus, HUD, queue and dialogs never overlap the overlay; they sit in the
  surrounding GPUI surface or replace the video area (for example the queue).
- All keyboard and mouse input is handled by Nova; mpv receives commands only
  over IPC.
- If MPV fails, Nova asks once before reopening the source in the native engine
  at the same position.

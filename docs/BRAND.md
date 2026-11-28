# Nova Player — brand & icon

Nova is a Windows 11 media player. Its identity is intentionally quiet: a dark
rounded tile with a single Windows-blue play mark. It reads at taskbar size, sits
naturally beside Fluent apps, and does not compete with video content.

![Nova icon, 512 px](../assets/nova.png)

## Palette

| Role | Colour | Used for |
| --- | --- | --- |
| Accent | `#0078D4` (Windows 11 blue) | Play mark, icon outline, selection, active items, links |
| Tile | `#12151B` | Icon background, near-black slate |
| Surface | `#202020` (210/255 alpha) | OSC and side panels over Mica |
| Text | `#F0F0F0` | Primary text |
| Secondary text | `#969696` | Timestamps, help text, muted controls |
| Error | `#FF6E6E` | Inline error line in the OSC |

The icon highlight is a translucent light blue, not a gradient. There is no
brand gradient anywhere in the UI.

## Typography

- **Segoe UI** (`C:\Windows\Fonts\segoeui.ttf`) for all text, with egui's bundled
  font as fallback if the file is missing.
- **Segoe Fluent Icons** (`C:\Windows\Fonts\SegoeIcons.ttf`) for transport and
  chrome glyphs; codepoints are listed in `src/theme.rs`.
- Timestamps are monospace; everything else is proportional.
- No custom font is shipped, so the player looks native on Windows and degrades
  gracefully elsewhere (the app is Windows-only in any case).

## Icon assets

| File | Purpose |
| --- | --- |
| `assets/nova.ico` | Multi-size app icon: 16, 32, 48, 256 px, PNG-compressed entries |
| `assets/nova.png` | 512 px master PNG for docs and store/artwork use |
| `assets/nova.rgba` | 256×256 straight-alpha RGBA bytes for the egui app icon |
| `assets/make_icon.ps1` | The only source of truth — regenerates all three |

Regenerate with:

```powershell
pwsh -NoProfile -ExecutionPolicy Bypass -File assets\make_icon.ps1
```

The script uses only .NET `System.Drawing` on Windows: no NuGet, no network,
no external image tool. Geometry is drawn at 4× and downscaled so the 16 px
entry stays legible.

## Windows 11 feel

Mica is applied to the main HWND (`DWMSBT_MAINWINDOW`), together with immersive
dark mode and a sheet-of-glass frame. Panels stay translucent so the wallpaper
shows through; the video canvas is opaque black. Corners are 8 px on windows,
10 px on the OSC, 6 px on widgets. The titlebar is custom-drawn with native
minimise / maximise / close glyphs and a measured drag region.

## App-icon integration (not done in `main.rs`)

The icon files are shipped but **not yet embedded in the executable**. The owner
of `src/main.rs` needs one line inside the `ViewportBuilder` chain:

```rust
.with_icon(egui::IconData {
    rgba: include_bytes!("../assets/nova.rgba").to_vec(),
    width: 256,
    height: 256,
})
```

`egui::IconData` is already available through the existing `egui` dependency;
no new crate is needed. The `.ico` is for a future resource-based build (and a
future installer), not for this call. `tools/build.ps1` does not modify `main.rs`.

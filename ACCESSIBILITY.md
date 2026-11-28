# Accessibility audit

Date: 2026-11-28

Scope: read-only review of the Windows UI, egui integration, theme tokens, layout code, and installed egui 0.37 sources. The app was not run. This audit changed no source files. `src/url_ui.rs` changed during the audit; this report was refreshed against the latest read, but its runtime focus behavior still needs a final recheck after the parallel edits settle.

## Top items

| Rank | Severity | Finding | Evidence | Smallest useful fix |
| --- | --- | --- | --- | --- |
| 1 | Critical | The Windows accessibility adapter is not enabled, so the egui tree is not delivered to screen readers. System clipboard support is also disabled, affecting URL entry and text fields. | `Cargo.toml:14` enables only `wgpu` and `default_fonts`. eframe 0.37 gates its AccessKit adapter and OS clipboard behind omitted features. | Add `accesskit` and `clipboard` to the eframe feature list. |
| 2 | Critical | Two invisible widgets enter the tab order. Focusing either suppresses all global player shortcuts. The titlebar drag region has no visible focus or keyboard action; the canvas loses seek, volume, speed, and track shortcuts. | `src/app.rs:969-973` uses focusable `Sense::click_and_drag()`. `src/app.rs:1315` uses focusable `Sense::click()`. `src/app.rs:586-589` suppresses shortcuts whenever any widget has focus. | Use non-focusable `Sense::CLICK \| Sense::DRAG` for the drag region and `Sense::CLICK` for the canvas, or make both named, visible, intentional controls and adjust shortcut scoping. |
| 3 | High | HUD contrast fails over bright video. The native blurred frame is painted after the dark fill, so it lightens the control surface instead of sitting behind a dark scrim. | `src/theme.rs:15-18`; `src/app.rs:1403-1434`. | Paint the sampled frame first, then a near-opaque dark HUD fill. Start with `HUD_FILL = from_rgba_unmultiplied(17, 17, 17, 240)`. |
| 4 | High | Focus has no reliable visible indicator. egui maps focus to its active widget style, but Nova changes only the fill alpha. Frameless titlebar buttons suppress even that change. | `src/theme.rs:126-138`; `src/app.rs:919-957`. | Add a two-point black/white focus ring outside every interactive control, including frameless titlebar buttons. |
| 5 | High | OSC auto-hide ignores keyboard focus. A focused transport control can disappear after 2.5 seconds while playing, and egui then drops focus. | `src/app.rs:885-893`, `src/app.rs:1350-1353`. | Pin the OSC while any OSC widget has focus, and restore focus when it returns. |
| 6 | High | The settings panel has no outer scroll area. At the 640x400 minimum, default-open sections can place controls and Save settings outside the clipped panel. The fixed 64-point bottom margin does not account for the taller error row. | `src/app.rs:1141-1203`; `src/settings.rs:337-535`. | Put the full settings body in a vertical scroll area and keep Save settings in a sticky footer. Reserve the error-aware OSC height. |
| 7 | High | Enabling AccessKit alone will not provide complete names, states, or announcements. Several controls remain unnamed, toggle names are static, sliders lack useful names, and errors are plain labels. | `src/app.rs:919-957`, `1118-1120`, `1458-1484`, `1500-1730`; `src/settings.rs:319-334`, `421-468`, `477-512`, `579-632`; `src/url_ui.rs:609-882`. | Add explicit accessible names, pressed/selected state, slider labels, and stable alert/status nodes. See the control table below. |
| 8 | High | Single-character global shortcuts have no off switch or remapping. This can trigger player actions during speech input and conflicts with WCAG 2.1.4. | `src/app.rs:603-648`. | Add a setting to disable single-key shortcuts, or scope them to a deliberately focused player region. Keep modifier shortcuts available. |
| 9 | Medium | Tab order runs against visual order in the titlebar, OSC tool group, and modal button rows because controls are created in right-to-left layouts. | `src/app.rs:918-957`, `1623-1730`; `src/url_ui.rs:629-640`, `760-774`, `848-864`. | Create controls in visual left-to-right order, or use an explicit focus order. |
| 10 | Medium | Windows high contrast, reduced motion, and localization are not handled. The UI forces dark visuals and Mica, contains hardcoded English, and has no RTL or locale-aware formatting path. | `src/theme.rs:98-139`; `src/win32.rs:22-50`; UI strings throughout `src/app.rs`, `src/settings.rs`, and `src/url_ui.rs`. | Detect system accessibility settings, provide opaque high-contrast tokens, disable nonessential motion, and extract user-facing strings into a catalog. |

## Keyboard and focus

### Verified in source

- Core transport, volume, speed, playlist, settings, fullscreen, open, and quit actions have keyboard routes. Native file dialogs come from `rfd` and should use the system dialog, but their accessibility was not tested.
- The titlebar drag region and video canvas are unintended focus stops. In egui 0.37, `Sense::click()` and `Sense::click_and_drag()` include `FOCUSABLE`. Neither response is given a role, label, or focus painting. The drag region also senses clicks but has no click handler.
- Because `Context::egui_wants_keyboard_input()` is true for any focused widget, the guard at `src/app.rs:586-589` is broader than its comment suggests. It suppresses global shortcuts on buttons, sliders, the canvas, and the titlebar drag region, not only text fields.
- No hard keyboard trap was found. egui modals restrict focus to the top modal layer, and the URL modal consumes Escape through `ModalResponse::should_close()`. Menus and popups also have egui keyboard handling.
- The latest URL code requests initial focus for the URL input, Loading Cancel, selected Quality choice, Preparing Cancel, and Error Retry/Cancel at `src/url_ui.rs:612-619`, `689-693`, `748-755`, `817-821`, and `849-860`. A focus guard also restores modal focus. These paths are present in source; their runtime behavior and focus return after cancellation are unverified.
- Quality choices use `[x]` and `[ ]` text plus egui selected state, so selection is not color-only. They are a set of selectable buttons rather than a named radio group or list box. Tab visits each choice; arrow keys move focus geometrically instead of changing the choice (`src/url_ui.rs:741-758`).
- The narrow volume popup has a Close button but no Escape handler. Global Escape only handles fullscreen and settings at `src/app.rs:649-655`.
- Global keyboard handling runs before `url_ui.show()` at `src/app.rs:782` and `src/app.rs:1355-1358`. That ordering can let Escape affect fullscreen or settings before the modal consumes it. The concurrent focus-guard work may change the result; this needs a GUI check.
- Settings search keeps focus in the text field, filters immediately, and has a Clear button. The result count is a plain label, not a status announcement. The virtualized mpv table lays out only visible rows, so keyboard discovery of all 754 options depends on scrolling or search.
- The OSC timer resets for global actions at `src/app.rs:662-664`, but not for Tab, Shift+Tab, arrow-key focus movement, or AccessKit focus requests.

### Minimal fixes

1. Replace the two accidental focusable senses with non-focusable bit combinations, or implement them as proper named controls with visible focus.
2. Keep global shortcuts suppressed for text edits and ordinary controls, but define a deliberate player-focus region if the canvas remains focusable.
3. Keep the new initial-focus paths, verify that the selected quality scrolls into view, and return focus to the invoking control after cancellation or successful playback.
4. Handle Escape for the volume popup and prevent global Escape handling while a URL modal is active.
5. Add `ctx.text_edit_focused()` or equivalent narrower checks only after testing Space/Enter behavior on focused buttons.

## Accessibility tree and announcements

### Verified in source

- egui 0.37 always has AccessKit node generation, but eframe only sends tree updates through `egui-winit` when the `accesskit` feature is enabled. The current build omits it. This is the primary screen-reader blocker.
- In egui 0.37, `Response::on_hover_text()` also supplies an accessible description and uses the tooltip as the accessible name when the widget has no name. The OSC transport tooltips are therefore useful once AccessKit is enabled. Tooltips are not a substitute for dynamic action names or state.
- No project code calls `accessible_name`, `labelled_by`, `accessibility_label`, or sets `Role::Alert`/`Role::Status`.
- Painted video, painted titles, and painted subtitle cues are not image or text widgets in the accessibility tree. The canvas is only an unnamed generic focusable node.

| Control | Current tree after AccessKit is enabled | Gap and minimal fix |
| --- | --- | --- |
| Previous, next, stop | Tooltip-derived names are usable. | Keep explicit names so they do not depend on tooltip implementation details. |
| Play/pause | Static name `Play / pause (Space)`. | Use `Play` or `Pause` for the current action. A toggle may also expose pressed state. |
| Mute | Static name `Mute (M)`, even while muted. | Use `Mute`/`Unmute`, expose pressed state, and keep volume value on the slider. |
| Speed | ComboBox is identified mainly by its selected value such as `1.00×`. | Name it `Playback speed`. |
| CC | Visible name `CC`; tooltip describes subtitles. State is conveyed by text color. | Use `Subtitles on/off/unavailable`, expose selected or disabled state, and keep a non-color indicator. |
| Playlist, settings | Tooltip names identify the action, but open state is not exposed. | Use `Hide/Show playlist` and `Hide/Show settings`, or expose expanded/pressed state. |
| Fullscreen | Static name `Fullscreen (F)`, even in fullscreen. | Use `Enter fullscreen`/`Exit fullscreen`. |
| Titlebar minimize/maximize/close | Private-use Segoe glyph is the only text. No tooltip or explicit name. | Add `Minimize`, `Maximize`/`Restore`, and `Close` accessible names. |
| Playlist add/remove | Add has a tooltip-derived name. Remove has only a close glyph. | Add `Remove <title>` and include the track title. |
| Seek slider | Unnamed slider with numeric value 0..1. | Name it `Seek` and expose a human value such as `1:23 of 4:56`, not only a fraction. |
| Volume sliders | Wide HUD slider gets a changing tooltip name such as `Volume 50%`. Popup slider has an empty label and no tooltip. | Use stable name `Volume`; expose the numeric percentage as the value. |
| Settings sliders | Volume, speed, subtitle size, and auto-hide have adjacent visual labels but no programmatic association. | Associate each visible label with its slider using `labelled_by`, or add an explicit accessible name. |
| Settings text fields and mpv rows | Labels are separate text. Search, paths, languages, option values, and empty checkboxes are unnamed or only named by their current value. | Name every input and associate option labels/docs with the corresponding control. |
| Errors | OSC error, URL validation error, and URL failure are ordinary labels. | Use a stable `Role::Alert` node updated only when the error changes. Keep Retry/Dismiss as named buttons. |
| Search results | Count is a plain label. | Use `Role::Status` and announce `N matching options` after filtering. |

Additional verified issues:

- URL validation refocuses the input, but the error text is not linked to it or announced. The failure modal focuses Retry/Cancel, but its message is still an ordinary label with no alert semantics.
- `Settings::save()` logs failures only. The visible Save settings button calls it at `src/settings.rs:528-531`, while the error-returning path is at `src/settings.rs:125-136`. A failed explicit save can look successful.
- The CC control remains enabled when no sidecar subtitles exist. Dimming is not disabled semantics, and the only explanation is a hover tooltip.
- Small icon-only Close buttons in settings, playlist rows, and the OSC error row do not all have a 24x24 point minimum target.

## Contrast

### Method

Ratios use WCAG relative luminance in sRGB. Translucent tokens were composited over black, white, `#202020` as a dark Mica estimate, and `#808080` as a mid-gray video frame. Normal text needs 4.5:1, large text 3:1, and meaningful icons/control boundaries 3:1. These are source-based estimates, not display measurements.

| Surface | Approximate composed color | Text `#F0F0F0` | Dim `#A0A0A0` | Error `#FF6E6E` | Result |
| --- | --- | --- | --- | --- | --- |
| Opaque settings `#1A1A1A` | `#1A1A1A` | 15.27:1 | 6.66:1 | 6.39:1 | Pass for normal text. |
| HUD over dark Mica `#202020` | `#313131` | 11.36:1 | 4.95:1 | 4.75:1 | Pass for normal text. |
| Translucent `PANEL` over white | `#4D4D4D` | 7.42:1 | 3.23:1 | 3.10:1 | Primary text passes; dim and error text fail. |
| HUD without sampled frame over white | `#858585` | 3.22:1 | 1.40:1 | 1.35:1 | Normal text and error text fail. Primary icons only barely clear 3:1. |
| Native HUD over mid-gray video | `#6F6F6F` | 4.39:1 | 1.91:1 | 1.84:1 | All normal text fails or is marginal. |
| Native HUD over white video | `#C0C0C0` | 1.59:1 | 1.44:1 | 1.50:1 | Text and primary icons fail. |
| Selected surface `#565656` | `#565656` | 6.44:1 | 2.81:1 | Not used | Selected playlist labels use `TEXT`; dim text would fail. |

The native HUD result follows the actual paint order at `src/app.rs:1426-1434`: frame fill, then blurred video at alpha 128, then the small inner layer. On a white frame, the fill is `#7C7C7C`, the image raises it to `#BEBEBE`, and the inner layer leaves about `#C0C0C0`.

Focus and disabled estimates:

- On the dark HUD, the inactive and active button fills differ by about 1.29:1. On the bright HUD the difference is about 1.13:1. This is not a 3:1 focus-appearance change.
- At egui's default 50% disabled alpha on `#1A1A1A`, primary text becomes about `#858585` at 4.74:1. Dim text becomes about `#5D5D5D` at 2.65:1, and error red about `#8D4444` at 2.52:1. Disabled controls are exempt from WCAG text contrast, but these states are hard to distinguish and CC is not actually disabled.

### Recommended tokens and composition

1. Paint `hud_blur` first. Then paint a near-opaque dark fill. `from_rgba_unmultiplied(17, 17, 17, 240)` keeps the existing `#111111` color and produces a worst-case white-video surface near `#323232` after the inner layer. Estimated ratios are about 11.2:1 for primary text, 4.9:1 for dim text, and 4.7:1 for error red.
2. Raise `PANEL` to alpha 245 or make playlist/menu panels opaque when they overlay video. A 245-alpha `#1C1C1C` panel over white is about `#252525`, which restores roughly 4.7:1 for dim text and 4.9:1 for error red.
3. Keep `TEXT`, `DIM`, and `ERROR` on guaranteed dark surfaces. Use `TEXT`, not `DIM`, for selected items.
4. Add a two-point focus ring with a black outer edge and white inner edge. A single white ring is not sufficient over bright video.
5. No fixed translucent palette can guarantee contrast over arbitrary video. An adaptive or near-opaque scrim is required. Error red should also be paired with the word `Error` or an icon, not used as the only signal.

## Resizing and DPI

### Verified in source

- The minimum window is 640x400 logical points (`src/main.rs:22-23`). egui layout uses points. At 200% scaling, logical space remains 640x400 and physical pixels double; this does not itself reduce the layout width.
- Below about 820 points of OSC content width, the volume slider is replaced by the popup behind the mute icon (`src/app.rs:1530-1539`, `1695-1729`). Time labels stay fixed at 44 points and the seek slider keeps a 56-point minimum. The arithmetic self-check at `src/app.rs:1875-1890` confirms a usable seek width at 640 points.
- The mpv overlay converts logical canvas coordinates with `pixels_per_point()` at `src/app.rs:1335-1343`.
- Playlist and settings can be open together, with minimum widths of 160 and 300 points (`src/app.rs:1065-1069`, `1142-1146`). The OSC is centered against the whole content rect, not the remaining video area, so it can overlap side panels.
- Long titlebar and playlist labels are not truncated. A long filename can consume the space needed by titlebar controls or push a playlist remove button out of view (`src/app.rs:912-916`, `1107-1118`). Audio-only titles are painted without wrapping or truncation (`src/app.rs:1257-1263`).
- The fixed 44-point time label can truncate long durations or localized time strings. The settings panel's fixed 64-point bottom inset is shorter than the 84-point OSC reserve used when an error is present.

### Unverified without a display

Actual clipping and overlap at 640x400, both side panels open, 200% scaling, long Unicode filenames, and mixed-DPI monitor moves were not tested. The code strongly suggests settings overflow at the minimum height, but the exact hidden controls depend on egui font metrics and panel clipping.

Minimum fixes are an outer settings scroll area, sticky Save button, title truncation with the full title exposed accessibly, playlist label truncation with a full accessible name, and OSC placement within the available content region.

## Motion, color, and system themes

### Verified in source

- OSC hide/show is instantaneous. There is no app-authored fade or transition to disable.
- Auto-hide is time-based and does not check focus. Reduced motion is not queried. egui's default scroll animation, kinetic scrolling, tooltip behavior, and loading spinner are left at their defaults because `src/theme.rs:98-107` changes spacing only.
- No rapid UI flashing was found. Video content can flash, but media-specific flashing cannot be assessed from player source and is not an app animation finding.
- Subtitle availability and on/off state use `DIM`, `ACCENT`, and `TEXT` on the same `CC` glyph (`src/app.rs:1636-1658`). Play/pause, mute, and fullscreen do change glyphs, which is a non-color cue.
- The palette is forced to `Visuals::dark()` (`src/theme.rs:109-139`). Mica and immersive dark mode are requested unconditionally when enabled (`src/win32.rs:22-50`). No Windows high-contrast or light-theme state is read.

Minimal fixes are to pin auto-hide on focus, honor the Windows animation preference, disable egui scroll animation/kinetic scrolling when reduced motion is requested, use a static loading indicator when motion is reduced, add a non-color CC state, and provide an opaque high-contrast palette based on Windows system colors. Custom-drawn Win32 client areas do not reliably inherit high-contrast colors automatically.

## Language and localization

### Verified in source

- Menus, settings, URL states, errors, tooltips, and status text are hardcoded English. Examples are at `src/app.rs:993-1058`, `src/settings.rs:353-469`, and `src/url_ui.rs:609-882`.
- Layout is LTR-only. Right-to-left layouts are used for control alignment, not language direction.
- Numbers use fixed dot-decimal formatting, such as speed at `src/app.rs:1677`. There is no locale-aware number or time formatting.
- URL titles and errors are truncated by character count, not visual width. Eighty CJK characters can be much wider than eighty Latin characters. Several other labels rely on pixel clipping or no clipping at all.
- Segoe UI and Segoe Icons are loaded from fixed Windows font paths with egui defaults as fallback (`src/theme.rs:65-95`). Target-script fallback coverage is not established.

The smallest useful localization step is to extract strings into a catalog module, keep full strings for accessibility names and tooltips, truncate only visual labels, and add RTL layout support if RTL languages are in scope. A broader localization framework can wait until supported languages are chosen.

## Other ranked fixes

1. High: surface explicit Save settings failures with an inline alert. `src/settings.rs:528-531` currently discards the error result.
2. Medium: announce settings search result counts and empty results through a status node. `src/settings.rs:506-512`.
3. Medium: give the volume popup an accessible name for its slider, initial focus, Escape handling, and focus return. `src/app.rs:1736-1765`.
4. Medium: use a named radio group or list box for quality choices. Keep focus on the selected choice and ensure it scrolls into view. `src/url_ui.rs:741-758`.
5. Low: enforce at least 24x24 point targets on small icon buttons in settings, playlist rows, and the OSC error row.

## Unverified checks requiring a GUI or assistive technology

No app execution or display inspection was performed. The following remain unverified:

- NVDA, Narrator, or another screen reader tree output after enabling AccessKit, including names, values, pressed state, and live announcements.
- Actual Tab and Shift+Tab order, visible focus, modal focus entry/return, Escape precedence, and focus behavior during OSC auto-hide.
- The final URL focus-guard implementation, because `src/url_ui.rs` changed during this audit.
- Real contrast on Mica wallpapers, HDR/video frames, and Windows color management. The table is a worst-case sRGB estimate.
- Clipping at 640x400 and 200% scaling, especially settings Save, both side panels, long titles, and the error-aware OSC reserve.
- Mixed-DPI movement of the mpv overlay and whether the native video window is exposed correctly to UIA.
- Windows high-contrast behavior with the borderless custom titlebar and forced dark Mica.
- Reduced-motion behavior with Windows animation settings.
- Keyboard and screen-reader behavior of `rfd` native file/folder dialogs.
- Media-specific photosensitive flashing, caption accuracy, and audio description needs.

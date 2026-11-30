//! Windows 11 native chrome: Mica backdrop, dark mode, rounded corners.
//! All calls are best-effort; older Windows builds simply ignore them.

#![cfg(windows)]

use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Foundation::{
    GetLastError, SetLastError, ERROR_SUCCESS, HGLOBAL, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute, DWMSBT_MAINWINDOW,
    DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_ROUND, DWM_SYSTEMBACKDROP_TYPE, DWM_WINDOW_CORNER_PREFERENCE,
};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, EnumDisplayMonitors, GetDC, GetDeviceCaps, GetMonitorInfoW, MonitorFromPoint,
    ReleaseDC, HDC, LOGPIXELSX, MONITORINFO, MONITORINFOEXW, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard, COPYDATASTRUCT,
};
use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::CF_UNICODETEXT;

use crate::window_state::MonitorInfo;
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
    VK_DOWN, VK_F11, VK_LEFT, VK_MEDIA_NEXT_TRACK, VK_MEDIA_PLAY_PAUSE, VK_MEDIA_PREV_TRACK,
    VK_MEDIA_STOP, VK_RIGHT, VK_UP, VK_VOLUME_MUTE,
};
use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass, ShellExecuteW};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyWindow, EnumChildWindows, EnumWindows,
    GetClassNameW, GetCursorPos, GetWindowLongPtrW, GetWindowRect, GetWindowTextW,
    GetWindowThreadProcessId, IsWindowVisible, IsZoomed, LoadIconW, LoadImageW,
    SendMessageTimeoutW, SendMessageW, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    GWLP_HWNDPARENT, GWLP_WNDPROC, GWL_EXSTYLE, GWL_STYLE, HICON, HTTRANSPARENT, ICON_BIG,
    ICON_SMALL, IDI_APPLICATION, IMAGE_ICON, LR_DEFAULTSIZE, LR_LOADFROMFILE, SMTO_ABORTIFHUNG,
    SMTO_BLOCK, SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE, SW_SHOW,
    SW_SHOWNOACTIVATE, SW_SHOWNORMAL, WINDOW_EX_STYLE, WM_COPYDATA, WM_NCHITTEST, WM_SETICON,
    WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
    WS_POPUP, WS_THICKFRAME, WS_VISIBLE,
};

/// Apply the Windows 11 window chrome once: dark mode, rounded DWM corners, a
/// sizing border (so `ViewportCommand::BeginResize` can resize a frameless
/// window) and, when enabled, Mica + a sheet-of-glass frame. All calls are
/// best-effort; older Windows builds simply ignore the unsupported attributes.
pub fn apply_window_chrome(hwnd: HWND, mica: bool) {
    unsafe {
        // Windows 11 22H2+; harmless no-op (HRESULT error) elsewhere.
        let dark: i32 = 1;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark as *const i32 as *const core::ffi::c_void,
            4,
        );

        // Rounded window corners. The custom titlebar is transparent at the top,
        // so DWM's rounded mask is not painted over by square client fills.
        let round: DWM_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &round as *const DWM_WINDOW_CORNER_PREFERENCE as *const core::ffi::c_void,
            4,
        );

        // winit strips WS_THICKFRAME from undecorated windows, which disables
        // OS-driven edge resize. Restore it while keeping our own titlebar.
        ensure_resizable(hwnd);

        if mica {
            let backdrop: DWM_SYSTEMBACKDROP_TYPE = DWMSBT_MAINWINDOW; // Mica
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_SYSTEMBACKDROP_TYPE,
                &backdrop as *const DWM_SYSTEMBACKDROP_TYPE as *const core::ffi::c_void,
                4,
            );

            // Extend the frame into the whole client area so Mica shows
            // everywhere not painted opaquely.
            let margins = MARGINS {
                cxLeftWidth: -1,
                cxRightWidth: -1,
                cyTopHeight: -1,
                cyBottomHeight: -1,
            };
            let _ = DwmExtendFrameIntoClientArea(hwnd, &margins as *const MARGINS);
        }
    }
}

/// winit rewrites GWL_STYLE whenever a window flag changes (maximize,
/// fullscreen, minimize...), stripping the sizing border we added. Re-apply it
/// cheaply each frame so edge resizing keeps working after those transitions.
pub fn ensure_resizable(hwnd: HWND) {
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
        if style & WS_THICKFRAME.0 as isize == 0 {
            let _ = SetWindowLongPtrW(hwnd, GWL_STYLE, style | WS_THICKFRAME.0 as isize);
        }
    }
}

/// Overlay hit-testing: HTTRANSPARENT is what actually makes mouse input pass
/// through to Nova (WS_EX_TRANSPARENT alone only affects paint order). All mouse
/// and right-click input therefore reaches the player UI, never mpv's VO window.
unsafe extern "system" fn overlay_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCHITTEST {
        return LRESULT(HTTRANSPARENT as isize);
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// Create the owned overlay HWND mpv renders into. A layered/transparent GPUI
/// window hides child HWNDs, so mpv gets its own top-level window owned by Nova;
/// WS_EX_TRANSPARENT + WS_EX_NOACTIVATE keep it click-through and unfocusable.
pub fn create_video_overlay(owner: HWND) -> Option<HWND> {
    unsafe {
        let hwnd = CreateWindowExW(
            WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            w!("STATIC"),
            w!("nova-video"),
            WS_POPUP | WS_VISIBLE | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
            0,
            0,
            16,
            16,
            Some(owner),
            None,
            None,
            None,
        )
        .ok()?;
        let _ = SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, owner.0 as isize);
        let _ = SetWindowLongPtrW(
            hwnd,
            GWLP_WNDPROC,
            overlay_proc as *const () as usize as isize,
        );
        Some(hwnd)
    }
}

/// Position the overlay in *screen* pixels (canvas rect is relative to the parent).
pub fn place_video_overlay(
    hwnd: HWND,
    parent: HWND,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    visible: bool,
) {
    unsafe {
        if w <= 0 || h <= 0 || !visible {
            let _ = ShowWindow(hwnd, SW_HIDE);
            return;
        }
        let mut origin = windows::Win32::Foundation::POINT { x: 0, y: 0 };
        let _ = ClientToScreen(parent, &mut origin);
        let (x, y) = (origin.x + x, origin.y + y);
        // Re-applying an unchanged rect every frame makes mpv's VO flicker;
        // this also tracks parent moves because ClientToScreen is re-read.
        let mut current = RECT::default();
        if IsWindowVisible(hwnd).as_bool()
            && GetWindowRect(hwnd, &mut current).is_ok()
            && current.left == x
            && current.top == y
            && current.right - current.left == w
            && current.bottom - current.top == h
        {
            return;
        }
        let _ = SetWindowPos(
            hwnd,
            None,
            x,
            y,
            w,
            h,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
        );
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    }
}

/// mpv embeds its VO as a child of the overlay. Make those children click-
/// through too, so Nova (never mpv) receives every mouse event.
pub fn harden_overlay_children(hwnd: HWND) {
    // A fixed subclass id makes this idempotent: calling it every frame
    // replaces our own ref data instead of stacking handlers, and Windows
    // removes the entry when the child HWND dies. No HWND cache to go stale.
    const CHILD_SUBCLASS_ID: usize = 0x4E56_4348;
    unsafe extern "system" fn child_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _id: usize,
        _ref: usize,
    ) -> LRESULT {
        if msg == WM_NCHITTEST {
            return LRESULT(HTTRANSPARENT as isize);
        }
        unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
    }
    unsafe extern "system" fn each(child: HWND, _: LPARAM) -> BOOL {
        unsafe {
            let ex = GetWindowLongPtrW(child, GWL_EXSTYLE);
            let wanted = (WS_EX_TRANSPARENT.0 | WS_EX_NOACTIVATE.0) as isize;
            if ex & wanted != wanted {
                let _ = SetWindowLongPtrW(child, GWL_EXSTYLE, ex | wanted);
            }
            let _ = SetWindowSubclass(child, Some(child_proc), CHILD_SUBCLASS_ID, child.0 as usize);
        }
        BOOL(1)
    }
    unsafe {
        let _ = EnumChildWindows(Some(hwnd), Some(each), LPARAM(0));
    }
}

pub fn hide_video_overlay(hwnd: HWND) {
    unsafe {
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
}

pub fn destroy_video_overlay(hwnd: HWND) {
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
}

struct FindMain {
    pid: u32,
    found: Option<HWND>,
}

unsafe extern "system" fn find_main_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = unsafe { &mut *(lparam.0 as *mut FindMain) };
    if unsafe { !IsWindowVisible(hwnd).as_bool() } {
        return BOOL(1);
    }
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid != state.pid {
        return BOOL(1);
    }
    let mut class = [0u16; 64];
    let class_len = unsafe { GetClassNameW(hwnd, &mut class) };
    let class = String::from_utf16_lossy(&class[..class_len.max(0) as usize]);
    if class != "Window Class" && class != "Zed::Window" {
        return BOOL(1);
    }
    let mut title = [0u16; 256];
    let title_len = unsafe { GetWindowTextW(hwnd, &mut title) };
    if title_len <= 0 {
        return BOOL(1);
    }
    state.found = Some(hwnd);
    BOOL(0)
}

/// Find the visible top-level player window belonging to this process. GPUI
/// uses the `Zed::Window` class (legacy eframe used `Window Class`); both are
/// accepted so geometry helpers keep working across the migration.
pub fn find_main_window() -> Option<HWND> {
    let mut state = FindMain {
        pid: std::process::id(),
        found: None,
    };
    unsafe {
        let _ = EnumWindows(
            Some(find_main_proc),
            LPARAM(&mut state as *mut FindMain as isize),
        );
    }
    state.found
}

/// Outer window rectangle in physical screen pixels: [x, y, width, height].
pub fn window_geometry(hwnd: HWND) -> Option<[i32; 4]> {
    unsafe {
        let mut r = RECT::default();
        GetWindowRect(hwnd, &mut r).ok()?;
        Some([r.left, r.top, r.right - r.left, r.bottom - r.top])
    }
}

pub fn is_maximized(hwnd: HWND) -> bool {
    unsafe { IsZoomed(hwnd).as_bool() }
}

/// Default window rect centered on the monitor under the cursor (physical px).
pub fn initial_window_geometry(preferred_w: i32, preferred_h: i32) -> Option<[i32; 4]> {
    unsafe {
        let mut cursor = POINT { x: 0, y: 0 };
        GetCursorPos(&mut cursor).ok()?;
        let monitor = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return None;
        }
        let work_w = info.rcWork.right - info.rcWork.left;
        let work_h = info.rcWork.bottom - info.rcWork.top;
        let w = preferred_w.min(work_w).max(640);
        let h = preferred_h.min(work_h).max(400);
        Some([
            info.rcWork.left + (work_w - w) / 2,
            info.rcWork.top + (work_h - h) / 2,
            w,
            h,
        ])
    }
}

/// Screen-space cursor position in physical pixels, for manual window dragging.
pub fn cursor_screen_pos() -> Option<(f32, f32)> {
    unsafe {
        let mut p = POINT { x: 0, y: 0 };
        GetCursorPos(&mut p).ok()?;
        Some((p.x as f32, p.y as f32))
    }
}

/// Outer window top-left in physical screen pixels.
pub fn window_outer_pos(hwnd: HWND) -> Option<(f32, f32)> {
    unsafe {
        let mut r = RECT::default();
        GetWindowRect(hwnd, &mut r).ok()?;
        Some((r.left as f32, r.top as f32))
    }
}

/// Move the frameless window manually. Unlike `ViewportCommand::StartDrag`,
/// this does not depend on WS_CAPTION semantics and keeps working alongside
/// the WS_THICKFRAME sizing border.
pub fn set_window_geometry(hwnd: HWND, x: i32, y: i32, w: i32, h: i32) {
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            None,
            x,
            y,
            w,
            h,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
        );
    }
}

/// Set the native titlebar/taskbar icon from an `.ico` file. Best effort: a
/// missing asset (for example a bare `cargo run`) leaves the default icon.
pub fn set_window_icon(hwnd: HWND, path: &Path) {
    if !path.is_file() {
        return;
    }
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let Ok(icon) = LoadImageW(
            None,
            PCWSTR(wide.as_ptr()),
            IMAGE_ICON,
            0,
            0,
            LR_LOADFROMFILE | LR_DEFAULTSIZE,
        ) else {
            return;
        };
        SendMessageW(
            hwnd,
            WM_SETICON,
            Some(WPARAM(ICON_BIG as usize)),
            Some(LPARAM(icon.0 as isize)),
        );
        SendMessageW(
            hwnd,
            WM_SETICON,
            Some(WPARAM(ICON_SMALL as usize)),
            Some(LPARAM(icon.0 as isize)),
        );
    }
}

/// Current clipboard text, if it is plain Unicode text. Used by the Torrent
/// button so a copied `magnet:` link can be opened without a text field.
pub fn clipboard_text() -> Option<String> {
    unsafe {
        OpenClipboard(None).ok()?;
        let text = (|| {
            if IsClipboardFormatAvailable(CF_UNICODETEXT.0 as u32).is_err() {
                return None;
            }
            let handle = GetClipboardData(CF_UNICODETEXT.0 as u32).ok()?;
            let memory = HGLOBAL(handle.0);
            let ptr = GlobalLock(memory) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let mut len = 0;
            while *ptr.add(len) != 0 {
                len += 1;
            }
            let value = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len));
            let _ = GlobalUnlock(memory);
            Some(value)
        })();
        let _ = CloseClipboard();
        text
    }
}

/// Open a media file's parent folder in Explorer without selecting or deleting it.
pub fn reveal_parent(path: &Path) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if !parent.is_dir() {
        return Err(format!("folder is unavailable: {}", parent.display()));
    }
    let wide: Vec<u16> = parent
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let result = ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(wide.as_ptr()),
            None,
            None,
            SW_SHOWNORMAL,
        );
        if result.0.is_null() {
            Err("could not open Explorer".into())
        } else {
            Ok(())
        }
    }
}

pub fn move_window_to(hwnd: HWND, x: f32, y: f32) {
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            None,
            x.round() as i32,
            y.round() as i32,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
        );
    }
}

/// Deliver one `NOVA-OPEN/1` envelope over `WM_COPYDATA`. The receiver returns
/// nonzero only after the bridge queues the open request.
pub fn send_open_handoff(hwnd: HWND, wire: &[u8]) -> Result<(), String> {
    if wire.is_empty() || wire.len() > crate::desktop_core::MAX_HANDOFF_BYTES + 4 {
        return Err("open handoff payload has an invalid size".into());
    }
    let mut data = COPYDATASTRUCT {
        dwData: crate::win32_message::COPYDATA_TAG_OPEN,
        cbData: wire.len() as u32,
        lpData: wire.as_ptr() as *mut core::ffi::c_void,
    };
    unsafe {
        SetLastError(ERROR_SUCCESS);
        let result = SendMessageTimeoutW(
            hwnd,
            WM_COPYDATA,
            WPARAM(0),
            LPARAM(&mut data as *mut COPYDATASTRUCT as isize),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            2000,
            None,
        );
        if result.0 != 0 {
            return Ok(());
        }
        let error = GetLastError().0 as i32;
        if error != ERROR_SUCCESS.0 as i32 {
            return Err(std::io::Error::from_raw_os_error(error).to_string());
        }
    }
    Err("target window rejected the open handoff (queue full or unavailable)".into())
}

/// RAII owner of Nova's global media hotkeys: every successfully registered id
/// is unregistered when the view drops.
pub struct MediaHotkeys {
    hwnd: HWND,
    ids: Vec<i32>,
}

impl Drop for MediaHotkeys {
    fn drop(&mut self) {
        unsafe {
            for id in &self.ids {
                let _ = UnregisterHotKey(Some(self.hwnd), *id);
            }
        }
    }
}

/// Register Ctrl+Alt media hotkeys. Discrete commands use `MOD_NOREPEAT`;
/// seek/volume keys deliberately omit it so holding them keeps repeating.
/// Failures are logged individually and never stop startup.
pub fn register_media_hotkeys(hwnd: HWND) -> MediaHotkeys {
    use crate::media_keys::MediaHotkey;
    let discrete = HOT_KEY_MODIFIERS(MOD_CONTROL.0 | MOD_ALT.0 | MOD_NOREPEAT.0);
    let held = HOT_KEY_MODIFIERS(MOD_CONTROL.0 | MOD_ALT.0);
    let discrete_bindings: [(MediaHotkey, u16); 6] = [
        (MediaHotkey::PlayPause, VK_MEDIA_PLAY_PAUSE.0),
        (MediaHotkey::Stop, VK_MEDIA_STOP.0),
        (MediaHotkey::Next, VK_MEDIA_NEXT_TRACK.0),
        (MediaHotkey::Previous, VK_MEDIA_PREV_TRACK.0),
        (MediaHotkey::Mute, VK_VOLUME_MUTE.0),
        (MediaHotkey::Fullscreen, VK_F11.0),
    ];
    let held_bindings: [(MediaHotkey, u16); 4] = [
        (MediaHotkey::SeekForward, VK_RIGHT.0),
        (MediaHotkey::SeekBack, VK_LEFT.0),
        (MediaHotkey::VolumeUp, VK_UP.0),
        (MediaHotkey::VolumeDown, VK_DOWN.0),
    ];
    let mut ids = Vec::new();
    for ((hotkey, key), mods) in discrete_bindings
        .into_iter()
        .map(|binding| (binding, discrete))
        .chain(held_bindings.into_iter().map(|binding| (binding, held)))
    {
        match unsafe { RegisterHotKey(Some(hwnd), hotkey.id(), mods, key as u32) } {
            Ok(()) => ids.push(hotkey.id()),
            Err(err) => crate::diag::warn(format_args!(
                "could not register media hotkey {:?}: {err}",
                hotkey
            )),
        }
    }
    MediaHotkeys { hwnd, ids }
}

/// RAII owner of the icon shown in the titlebar, taskbar and notification area.
/// A bundled `.ico` is preferred; a stock icon keeps tray setup working from a
/// bare `cargo run` where `assets/nova.ico` is absent.
pub struct AppIcon {
    icon: HICON,
    owned: bool,
}

impl AppIcon {
    pub fn load() -> Option<Self> {
        if let Ok(exe) = std::env::current_exe() {
            let path = exe.parent()?.join("assets").join("nova.ico");
            if path.is_file() {
                let wide: Vec<u16> = path
                    .as_os_str()
                    .encode_wide()
                    .chain(std::iter::once(0))
                    .collect();
                if let Ok(icon) = unsafe {
                    LoadImageW(
                        None,
                        PCWSTR(wide.as_ptr()),
                        IMAGE_ICON,
                        0,
                        0,
                        LR_LOADFROMFILE | LR_DEFAULTSIZE,
                    )
                } {
                    return Some(Self {
                        icon: HICON(icon.0),
                        owned: true,
                    });
                }
            }
        }
        unsafe { LoadIconW(None, IDI_APPLICATION) }
            .ok()
            .map(|icon| Self { icon, owned: false })
    }

    pub fn handle(&self) -> HICON {
        self.icon
    }
}

impl Drop for AppIcon {
    fn drop(&mut self) {
        if self.owned {
            let _ = unsafe { DestroyIcon(self.icon) };
        }
    }
}

/// Apply the mini-player window policy to an existing top-level window. Only
/// called when the policy actually changes, so the taskbar entry and z-order
/// are not churned every frame.
pub fn apply_window_policy(hwnd: HWND, policy: crate::mini_player::WindowPolicy) {
    use crate::win32_tray::window_ex_style_for_policy;
    unsafe {
        let base = WINDOW_EX_STYLE(GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32);
        let wanted = window_ex_style_for_policy(policy, base);
        if wanted != base {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, wanted.0 as isize);
        }
        let _ = ShowWindow(
            hwnd,
            if policy.focus_on_show {
                SW_SHOW
            } else {
                SW_SHOWNOACTIVATE
            },
        );
    }
}

fn monitor_rect(monitor: windows::Win32::Graphics::Gdi::HMONITOR) -> Option<MonitorInfo> {
    let mut info = MONITORINFOEXW {
        monitorInfo: MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFOEXW>() as u32,
            ..Default::default()
        },
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(monitor, &mut info.monitorInfo) }.as_bool() {
        return None;
    }
    let len = info
        .szDevice
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(32);
    let rect =
        |r: RECT| crate::window_state::Rect::new(r.left, r.top, r.right - r.left, r.bottom - r.top);
    Some(MonitorInfo::new(
        String::from_utf16_lossy(&info.szDevice[..len]),
        rect(info.monitorInfo.rcMonitor),
        rect(info.monitorInfo.rcWork),
    ))
}

/// Stock icon reused for the play/pause/error taskbar badges. It is owned by
/// Windows and must never be destroyed by us.
pub fn overlay_icons() -> crate::taskbar::OverlayIcons {
    let icon = unsafe { LoadIconW(None, IDI_APPLICATION) }.ok();
    crate::taskbar::OverlayIcons {
        play: icon,
        pause: icon,
        error: icon,
    }
}

/// Hide a window without destroying it; the tray icon is the way back.
pub fn hide_window(hwnd: HWND) {
    unsafe {
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
}

/// Current monitors in enumeration order, with work areas for restore clamping.
pub fn monitor_infos() -> Vec<MonitorInfo> {
    let mut monitors = Vec::new();
    unsafe extern "system" fn each(
        monitor: windows::Win32::Graphics::Gdi::HMONITOR,
        _dc: HDC,
        _area: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let monitors = unsafe { &mut *(data.0 as *mut Vec<MonitorInfo>) };
        if let Some(info) = monitor_rect(monitor) {
            monitors.push(info);
        }
        BOOL(1)
    }
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(each),
            LPARAM(&mut monitors as *mut Vec<MonitorInfo> as isize),
        );
    }
    monitors
}

/// Monitor containing a window rect's center, used when saving state.
pub fn monitor_info_for_rect(rect: crate::window_state::Rect) -> Option<MonitorInfo> {
    let (x, y) = rect.center();
    let monitor = unsafe {
        MonitorFromPoint(
            POINT {
                x: x.round() as i32,
                y: y.round() as i32,
            },
            MONITOR_DEFAULTTONEAREST,
        )
    };
    monitor_rect(monitor)
}

/// System DPI scale from the primary screen DC (96 DPI = 1.0).
pub fn system_scale() -> f32 {
    unsafe {
        let dc = GetDC(None);
        if dc.0.is_null() {
            return 1.0;
        }
        let dpi = GetDeviceCaps(Some(dc), LOGPIXELSX);
        ReleaseDC(None, dc);
        if dpi > 0 {
            (dpi as f32 / 96.0).clamp(0.25, 4.0)
        } else {
            1.0
        }
    }
}

//! Windows 11 native chrome: Mica backdrop, dark mode, rounded corners.
//! All calls are best-effort; older Windows builds simply ignore them.

#![cfg(windows)]

use windows::core::{w, BOOL};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute, DWMSBT_MAINWINDOW,
    DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_ROUND, DWM_SYSTEMBACKDROP_TYPE, DWM_WINDOW_CORNER_PREFERENCE,
};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, EnumWindows, GetClassNameW, GetCursorPos,
    GetWindowLongPtrW, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
    IsZoomed, SetWindowLongPtrW, SetWindowPos, ShowWindow, GWLP_HWNDPARENT, GWLP_WNDPROC,
    GWL_STYLE, HTTRANSPARENT, SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE,
    SW_SHOWNOACTIVATE, WM_NCHITTEST, WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP, WS_THICKFRAME, WS_VISIBLE,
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
        // so DWM's rounded mask is not painted over by square egui fills.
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
/// and right-click input therefore reaches egui, never mpv's VO window.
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

/// Create the owned overlay HWND mpv renders into. A layered/transparent eframe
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
        let _ = SetWindowPos(
            hwnd,
            None,
            origin.x + x,
            origin.y + y,
            w,
            h,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
        );
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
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

/// eframe exposes its internal `Winit Thread Event Target` through the raw
/// window handle on this winit version. Find the actual visible top-level
/// `Window Class` window belonging to this process instead.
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

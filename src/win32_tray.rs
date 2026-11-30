//! Win32 notification icon and mini-player menu foundation.
//!
//! `TrayIcon` owns the shell registration and a window subclass. Poll it on the
//! window's UI thread with [`TrayIcon::poll`]. Events use a bounded, non-blocking
//! channel, and a `TaskbarCreated` message re-adds an icon that is still wanted.
//! No GPUI or winit types are used here.

#![cfg(windows)]

use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};

use unicode_segmentation::UnicodeSegmentation;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::UI::Shell::{
    DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass, Shell_NotifyIconW, NIF_ICON,
    NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIN_SELECT, NOTIFYICONDATAW,
    NOTIFY_ICON_DATA_FLAGS, NOTIFY_ICON_MESSAGE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, IsWindow, RegisterWindowMessageW,
    SetForegroundWindow, TrackPopupMenu, HICON, HMENU, MENU_ITEM_FLAGS, MF_CHECKED, MF_ENABLED,
    MF_GRAYED, MF_STRING, MF_UNCHECKED, TPM_BOTTOMALIGN, TPM_NONOTIFY, TPM_RETURNCMD,
    TPM_RIGHTALIGN, TPM_RIGHTBUTTON, TRACK_POPUP_MENU_FLAGS, WINDOW_EX_STYLE, WM_APP,
    WM_LBUTTONDBLCLK, WM_NCDESTROY, WM_RBUTTONUP, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
};

use crate::mini_player::{metadata_label, MiniAction, TrayMenuItem, WindowPolicy};

/// Application-defined callback message sent to the tray icon's owner window.
pub const WM_APP_TRAY: u32 = WM_APP + 1;
/// Identifier shared by the callback message and all shell icon operations.
pub const TRAY_ICON_ID: u32 = 1;
/// `NOTIFYICONDATAW::szTip` has 128 UTF-16 code units, including the terminator.
pub const TOOLTIP_MAX_UTF16: usize = 127;

// windows-rs 0.62 does not export NIN_KEYSELECT.
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;
const TRAY_QUEUE_CAPACITY: usize = 32;

/// Flags used for the native tray context menu.
pub const CONTEXT_MENU_FLAGS: TRACK_POPUP_MENU_FLAGS = TRACK_POPUP_MENU_FLAGS(
    TPM_RIGHTBUTTON.0 | TPM_RIGHTALIGN.0 | TPM_BOTTOMALIGN.0 | TPM_RETURNCMD.0 | TPM_NONOTIFY.0,
);

/// A validated notification-area event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayEvent {
    Activate,
    ContextMenu,
}

/// Map a [`MiniAction`] to a positive Win32 menu command id.
pub fn command_id(action: MiniAction) -> u32 {
    match action {
        MiniAction::Show => 1,
        MiniAction::Hide => 2,
        MiniAction::ShowMini => 3,
        MiniAction::RestoreFull => 4,
        MiniAction::PlayPause => 5,
        MiniAction::Next => 6,
        MiniAction::Previous => 7,
        MiniAction::Mute => 8,
        MiniAction::ToggleAlwaysOnTop => 9,
        MiniAction::OpenFile => 10,
        MiniAction::Settings => 11,
        MiniAction::Quit => 12,
    }
}

/// Map a Win32 menu command id back to the shared mini-player action set.
pub fn action_for_command(command: u32) -> Option<MiniAction> {
    Some(match command {
        1 => MiniAction::Show,
        2 => MiniAction::Hide,
        3 => MiniAction::ShowMini,
        4 => MiniAction::RestoreFull,
        5 => MiniAction::PlayPause,
        6 => MiniAction::Next,
        7 => MiniAction::Previous,
        8 => MiniAction::Mute,
        9 => MiniAction::ToggleAlwaysOnTop,
        10 => MiniAction::OpenFile,
        11 => MiniAction::Settings,
        12 => MiniAction::Quit,
        _ => return None,
    })
}

/// Convert a tray model item to `AppendMenuW` flags.
pub fn menu_item_flags(item: &TrayMenuItem) -> MENU_ITEM_FLAGS {
    let mut flags = MF_STRING;
    flags |= if item.checked {
        MF_CHECKED
    } else {
        MF_UNCHECKED
    };
    flags |= if item.enabled { MF_ENABLED } else { MF_GRAYED };
    flags
}

/// Derive creation-time extended styles from the mini-player window policy.
///
/// The caller creates the mini window with these flags. Do not use this to
/// retrofit the existing full window, whose taskbar entry must remain visible.
pub fn window_ex_style_for_policy(policy: WindowPolicy, base: WINDOW_EX_STYLE) -> WINDOW_EX_STYLE {
    let mut style = base;
    if policy.hide_from_taskbar {
        style |= WS_EX_TOOLWINDOW;
        style &= !WS_EX_APPWINDOW;
    } else {
        style &= !WS_EX_TOOLWINDOW;
    }
    if policy.always_on_top {
        style |= WS_EX_TOPMOST;
    } else {
        style &= !WS_EX_TOPMOST;
    }
    style
}

/// Show [`crate::mini_player::MiniPlayer::tray_menu`] as a native context menu and return its action.
///
/// Call this only from the owner window's UI thread. The native menu loop is
/// modal; tray message delivery and polling never block.
pub fn show_context_menu(
    hwnd: HWND,
    menu: &[TrayMenuItem],
    position: Option<POINT>,
) -> io::Result<Option<MiniAction>> {
    if unsafe { !IsWindow(Some(hwnd)).as_bool() } {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid tray menu owner window",
        ));
    }
    if menu.is_empty() {
        return Ok(None);
    }

    struct MenuGuard(HMENU);
    impl Drop for MenuGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = DestroyMenu(self.0);
            }
        }
    }

    let menu_handle = unsafe { CreatePopupMenu() }
        .map_err(|err| io::Error::other(format!("CreatePopupMenu failed: {err}")))?;
    let _menu_guard = MenuGuard(menu_handle);
    for item in menu {
        let label: Vec<u16> = item.label.encode_utf16().chain(Some(0)).collect();
        unsafe {
            AppendMenuW(
                menu_handle,
                menu_item_flags(item),
                command_id(item.action) as usize,
                PCWSTR(label.as_ptr()),
            )
        }
        .map_err(|err| {
            io::Error::other(format!("AppendMenuW failed for {:?}: {err}", item.action))
        })?;
    }

    let position = match position {
        Some(position) => position,
        None => {
            let mut cursor = POINT::default();
            unsafe { GetCursorPos(&mut cursor) }
                .map_err(|err| io::Error::other(format!("GetCursorPos failed: {err}")))?;
            cursor
        }
    };

    unsafe {
        // Without foreground ownership, dismissing the menu can leave it visible.
        let _ = SetForegroundWindow(hwnd);
    }
    let selected = unsafe {
        TrackPopupMenu(
            menu_handle,
            CONTEXT_MENU_FLAGS,
            position.x,
            position.y,
            None,
            hwnd,
            None,
        )
    };
    let command = selected.0 as u32;
    if command == 0 {
        // TPM_RETURNCMD reports both dismissal and failure as zero; fail open.
        return Ok(None);
    }
    action_for_command(command).map(Some).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unknown tray menu command {command}"),
        )
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct IconLifecycle {
    desired: bool,
    present: bool,
}

impl IconLifecycle {
    fn added(&mut self, success: bool) {
        self.desired = true;
        self.present = success;
    }

    fn deleted(&mut self, success: bool) {
        self.desired = false;
        if success {
            self.present = false;
        }
    }

    fn taskbar_created(&mut self) {
        self.present = false;
    }
}

struct IconRegistration {
    hwnd: HWND,
    icon: HICON,
    tooltip: [u16; 128],
    lifecycle: IconLifecycle,
}

impl IconRegistration {
    fn add(&mut self) -> io::Result<()> {
        let result = self.notify(NIM_ADD, true);
        self.lifecycle.added(result.is_ok());
        result
    }

    fn update(&mut self, icon: HICON, tooltip: &str) -> io::Result<()> {
        if !self.lifecycle.present {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "tray icon is not registered",
            ));
        }
        self.icon = icon;
        self.tooltip = tooltip_units(tooltip);
        self.notify(NIM_MODIFY, true)
    }

    fn delete(&mut self) -> io::Result<()> {
        if !self.lifecycle.present {
            self.lifecycle.desired = false;
            return Ok(());
        }
        let result = self.notify(NIM_DELETE, false);
        self.lifecycle.deleted(result.is_ok());
        result
    }

    fn notify(&self, message: NOTIFY_ICON_MESSAGE, include_data: bool) -> io::Result<()> {
        let flags = if include_data {
            NIF_MESSAGE | NIF_ICON | NIF_TIP
        } else {
            NOTIFY_ICON_DATA_FLAGS(0)
        };
        let data = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_ICON_ID,
            uFlags: flags,
            uCallbackMessage: if include_data { WM_APP_TRAY } else { 0 },
            hIcon: if include_data {
                self.icon
            } else {
                HICON::default()
            },
            szTip: if include_data { self.tooltip } else { [0; 128] },
            ..Default::default()
        };
        if unsafe { Shell_NotifyIconW(message, &data) }.as_bool() {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

impl Drop for IconRegistration {
    fn drop(&mut self) {
        if self.lifecycle.present && unsafe { IsWindow(Some(self.hwnd)).as_bool() } {
            let _ = self.delete();
        }
    }
}

/// Owns one notification icon, its callback subclass and its event queue.
///
/// The caller owns `hwnd` and `icon`. Keep the icon alive while it is registered.
/// Dropping this value removes the subclass and then deletes the shell icon.
pub struct TrayIcon {
    // Fields drop in declaration order: stop callbacks before deleting the icon.
    bridge: TrayBridge,
    icon: IconRegistration,
}

impl TrayIcon {
    /// Add an icon for `hwnd` and install its callback subclass.
    pub fn new(hwnd: HWND, icon: HICON, tooltip: &str) -> io::Result<Self> {
        let bridge = TrayBridge::install(hwnd)?;
        let mut icon = IconRegistration {
            hwnd,
            icon,
            tooltip: tooltip_units(tooltip),
            lifecycle: IconLifecycle::default(),
        };
        icon.add()?;
        Ok(Self { bridge, icon })
    }

    /// Replace the icon image and tooltip with `NIM_MODIFY`.
    pub fn update(&mut self, icon: HICON, tooltip: &str) -> io::Result<()> {
        self.icon.update(icon, tooltip)
    }

    /// Delete the icon with `NIM_DELETE`. Repeated deletion is a no-op.
    pub fn delete(&mut self) -> io::Result<()> {
        self.icon.delete()
    }

    /// Re-add the icon after explicit deletion or taskbar recreation.
    pub fn readd(&mut self) -> io::Result<()> {
        self.icon.add()
    }

    /// Whether the shell is believed to hold the icon.
    pub fn is_registered(&self) -> bool {
        self.icon.lifecycle.present
    }

    /// Poll one event without blocking. `TaskbarCreated` is handled internally.
    pub fn poll(&mut self) -> io::Result<Option<TrayEvent>> {
        match self.bridge.receiver().try_recv() {
            Ok(BridgeEvent::TaskbarCreated) => {
                if self.icon.lifecycle.desired {
                    self.icon.lifecycle.taskbar_created();
                    self.readd()?;
                }
                Ok(None)
            }
            Ok(BridgeEvent::Activate) => Ok(Some(TrayEvent::Activate)),
            Ok(BridgeEvent::ContextMenu) => Ok(Some(TrayEvent::ContextMenu)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "tray callback bridge disconnected",
            )),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BridgeEvent {
    Activate,
    ContextMenu,
    TaskbarCreated,
}

fn tray_callback_event(code: u32) -> Option<BridgeEvent> {
    match code {
        NIN_SELECT | NIN_KEYSELECT | WM_LBUTTONDBLCLK => Some(BridgeEvent::Activate),
        WM_RBUTTONUP => Some(BridgeEvent::ContextMenu),
        _ => None,
    }
}

fn tooltip_units(raw: &str) -> [u16; 128] {
    let label = metadata_label(raw, TOOLTIP_MAX_UTF16);
    let bounded = if label.encode_utf16().count() <= TOOLTIP_MAX_UTF16 {
        label
    } else {
        let mut prefix = String::new();
        let mut used = 0;
        for grapheme in label.graphemes(true) {
            let width = grapheme.encode_utf16().count();
            if used + width + 1 > TOOLTIP_MAX_UTF16 {
                break;
            }
            prefix.push_str(grapheme);
            used += width;
        }
        prefix.push('…');
        prefix
    };
    let mut units = [0u16; 128];
    for (len, unit) in bounded.encode_utf16().enumerate() {
        units[len] = unit;
    }
    units
}

#[derive(Clone)]
struct ActiveBridge {
    hwnd: isize,
    callback_message: u32,
    icon_id: u32,
    taskbar_created: u32,
    sender: TraySender,
}

static ACTIVE: Mutex<Vec<(usize, ActiveBridge)>> = Mutex::new(Vec::new());
static NEXT_ID: AtomicUsize = AtomicUsize::new(1);

fn active() -> MutexGuard<'static, Vec<(usize, ActiveBridge)>> {
    ACTIVE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Clone)]
struct TraySender {
    inner: Arc<Mutex<Option<SyncSender<BridgeEvent>>>>,
}

impl TraySender {
    fn try_send(&self, event: BridgeEvent) -> Result<(), TrySendError<BridgeEvent>> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(sender) => sender.try_send(event),
            None => Err(TrySendError::Disconnected(event)),
        }
    }

    fn stop(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        *guard = None;
    }
}

struct TrayBridge {
    hwnd: HWND,
    id: usize,
    receiver: Receiver<BridgeEvent>,
    sender: TraySender,
}

impl TrayBridge {
    fn install(hwnd: HWND) -> io::Result<Self> {
        if unsafe { !IsWindow(Some(hwnd)).as_bool() } {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid tray icon owner window",
            ));
        }
        let taskbar_created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
        if taskbar_created == 0 {
            return Err(io::Error::last_os_error());
        }
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = sync_channel(TRAY_QUEUE_CAPACITY);
        let sender = TraySender {
            inner: Arc::new(Mutex::new(Some(sender))),
        };
        {
            let mut slot = active();
            if slot.iter().any(|(_, state)| state.hwnd == hwnd.0 as isize) {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "a tray icon bridge is already installed for this window",
                ));
            }
            slot.push((
                id,
                ActiveBridge {
                    hwnd: hwnd.0 as isize,
                    callback_message: WM_APP_TRAY,
                    icon_id: TRAY_ICON_ID,
                    taskbar_created,
                    sender: sender.clone(),
                },
            ));
        }
        let installed = unsafe { SetWindowSubclass(hwnd, Some(tray_proc), id, 0) };
        if !installed.as_bool() {
            active().retain(|(entry, _)| *entry != id);
            sender.stop();
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            hwnd,
            id,
            receiver,
            sender,
        })
    }

    fn receiver(&self) -> &Receiver<BridgeEvent> {
        &self.receiver
    }
}

impl Drop for TrayBridge {
    fn drop(&mut self) {
        self.sender.stop();
        active().retain(|(entry, _)| *entry != self.id);
        unsafe {
            if IsWindow(Some(self.hwnd)).as_bool() {
                let _ = RemoveWindowSubclass(self.hwnd, Some(tray_proc), self.id);
            }
        }
    }
}

unsafe extern "system" fn tray_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    _ref_data: usize,
) -> LRESULT {
    if msg == WM_NCDESTROY {
        active().retain(|(entry, _)| *entry != id);
        return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    }
    // Snapshot under the slot lock, then release it before locking the sender;
    // teardown takes those locks in the opposite order.
    let state = {
        let slot = active();
        slot.iter()
            .find(|(entry, state)| *entry == id && state.hwnd == hwnd.0 as isize)
            .map(|(_, state)| state.clone())
    };
    let handled = state.and_then(|state| dispatch(&state.sender, msg, wparam, lparam, &state));
    match handled {
        Some(result) => result,
        None => unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) },
    }
}

fn dispatch(
    sender: &TraySender,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    state: &ActiveBridge,
) -> Option<LRESULT> {
    if msg == state.taskbar_created {
        let _ = sender.try_send(BridgeEvent::TaskbarCreated);
        return Some(LRESULT(0));
    }
    if msg != state.callback_message || wparam.0 as u32 != state.icon_id {
        return None;
    }
    let event = tray_callback_event(lparam.0 as u32)?;
    let _ = sender.try_send(event);
    Some(LRESULT(0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mini_player::{MiniMode, MiniPlayer};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, LoadIconW, IDI_APPLICATION,
    };

    fn tooltip_text(raw: &str) -> String {
        let units = tooltip_units(raw);
        let len = units
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(units.len());
        String::from_utf16(&units[..len]).unwrap()
    }

    #[test]
    fn tooltip_is_clean_nul_terminated_and_bounded() {
        assert_eq!(tooltip_text("  A\n\tB\u{200b}C "), "A B C");
        let long = tooltip_text(&"a".repeat(300));
        assert_eq!(long.chars().count(), TOOLTIP_MAX_UTF16);
        assert!(long.ends_with('…'));
        assert_eq!(long.matches('a').count(), TOOLTIP_MAX_UTF16 - 1);

        let emoji = tooltip_text(&"🏳️‍🌈".repeat(40));
        assert!(emoji.encode_utf16().count() <= TOOLTIP_MAX_UTF16);
        assert!(emoji.ends_with("🏳️‍🌈…"));
        assert!(!emoji.contains('\0'));
    }

    #[test]
    fn command_ids_round_trip_and_reject_unknown_values() {
        for action in [
            MiniAction::Show,
            MiniAction::Hide,
            MiniAction::ShowMini,
            MiniAction::RestoreFull,
            MiniAction::PlayPause,
            MiniAction::Next,
            MiniAction::Previous,
            MiniAction::Mute,
            MiniAction::ToggleAlwaysOnTop,
            MiniAction::OpenFile,
            MiniAction::Settings,
            MiniAction::Quit,
        ] {
            assert_eq!(action_for_command(command_id(action)), Some(action));
        }
        assert_eq!(action_for_command(0), None);
        assert_eq!(action_for_command(13), None);
    }

    #[test]
    fn menu_and_window_flags_follow_the_model() {
        let item = TrayMenuItem {
            action: MiniAction::PlayPause,
            label: "Play",
            enabled: false,
            checked: true,
        };
        assert_eq!(menu_item_flags(&item), MF_STRING | MF_CHECKED | MF_GRAYED);
        assert_eq!(
            CONTEXT_MENU_FLAGS,
            TPM_RIGHTBUTTON | TPM_RIGHTALIGN | TPM_BOTTOMALIGN | TPM_RETURNCMD | TPM_NONOTIFY
        );

        let policy = WindowPolicy {
            hide_from_taskbar: true,
            focus_on_show: false,
            always_on_top: true,
            minimize_to_tray: true,
        };
        let style = window_ex_style_for_policy(policy, WS_EX_APPWINDOW);
        assert_eq!(style, WS_EX_TOOLWINDOW | WS_EX_TOPMOST);
        let policy = WindowPolicy {
            hide_from_taskbar: false,
            always_on_top: false,
            ..policy
        };
        assert_eq!(
            window_ex_style_for_policy(policy, WS_EX_APPWINDOW | style),
            WS_EX_APPWINDOW
        );
    }

    #[test]
    fn icon_lifecycle_keeps_desired_and_present_state_separate() {
        let mut state = IconLifecycle::default();
        state.added(false);
        assert!(state.desired);
        assert!(!state.present);

        state.added(true);
        assert!(state.present);
        state.taskbar_created();
        assert!(state.desired);
        assert!(!state.present);
        state.added(false);
        assert!(state.desired);
        assert!(!state.present);

        state.added(true);
        state.deleted(false);
        assert!(!state.desired);
        assert!(state.present);
        state.deleted(true);
        assert!(!state.desired);
        assert!(!state.present);
    }

    #[test]
    fn callback_codes_map_to_non_blocking_events() {
        assert_eq!(tray_callback_event(NIN_SELECT), Some(BridgeEvent::Activate));
        assert_eq!(
            tray_callback_event(NIN_KEYSELECT),
            Some(BridgeEvent::Activate)
        );
        assert_eq!(
            tray_callback_event(WM_RBUTTONUP),
            Some(BridgeEvent::ContextMenu)
        );
        assert_eq!(tray_callback_event(WM_RBUTTONUP + 1), None);
    }

    #[test]
    fn tray_menu_supplies_the_native_menu_model() {
        let mut player = MiniPlayer::default();
        player.hide_to_tray();
        player
            .transport_mut()
            .set_track(Some(std::path::PathBuf::from("song.mp3")));
        player.apply(MiniAction::Mute);
        let menu = player.tray_menu();
        let mute = menu
            .iter()
            .find(|item| item.action == MiniAction::Mute)
            .unwrap();
        assert!(mute.enabled);
        assert!(mute.checked);
        assert_eq!(menu_item_flags(mute), MF_STRING | MF_CHECKED | MF_ENABLED);
        assert_eq!(player.mode(), MiniMode::Hidden);
        assert_eq!(player.transport().title, "song");
    }

    #[test]
    #[ignore = "requires an interactive Windows shell"]
    fn shell_notify_icon_live_round_trip() {
        struct TestWindow(HWND);
        impl Drop for TestWindow {
            fn drop(&mut self) {
                unsafe {
                    let _ = DestroyWindow(self.0);
                }
            }
        }

        unsafe {
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("nova-tray-test"),
                windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let window = TestWindow(hwnd);
            let icon = LoadIconW(None, IDI_APPLICATION).unwrap();
            let mut tray = TrayIcon::new(hwnd, icon, "Nova test").unwrap();
            assert!(tray.is_registered());
            tray.update(icon, "Nova updated").unwrap();
            tray.delete().unwrap();
            assert!(!tray.is_registered());
            tray.readd().unwrap();
            assert!(tray.is_registered());
            drop(tray);
            drop(window);
        }
    }
}

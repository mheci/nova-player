//! UI-free Win32 message bridge for the main GPUI (`Zed::Window`) HWND.
//!
//! Subclasses the window with `SetWindowSubclass` and turns single-instance,
//! media-key and drag/drop messages into bounded channel events. Everything
//! else is chained with `DefSubclassProc`, so GPUI / winit and any subclass
//! installed later keep seeing their messages. No UI is created here and no
//! shell command is ever executed: payloads are validated before they are
//! emitted.
//!
//! Integration (not done here):
//! 1. Keep the bridge next to the existing `hwnd` in `GpuiPlayer`; after
//!    `win32::find_main_window()` succeeds, call `MessageBridge::install(hwnd)`.
//! 2. In `GpuiPlayer::update`, drain `bridge.receiver().try_recv()` like the
//!    existing `torrent_rx` and route `WindowMessage::Open` through
//!    `desktop_core::expand`, `DropFiles` through the existing media/playlist
//!    open path and `Media` through the transport actions.
//! 3. To hand off from a second instance, call `win32::send_open_handoff`. It
//!    sends the `desktop_core::encode_handoff` bytes over `WM_COPYDATA` with a
//!    bounded timeout and treats a zero receiver result as rejection.
//! 4. Register media hotkeys with ids the integrator maps in `MediaAction::Hotkey`.
//!    `WM_APPCOMMAND` needs no registration.
//!
//! Dropping the bridge removes only our subclass (by id) and disables every
//! sender; `WM_NCDESTROY` drops the routing entry without touching foreign
//! subclasses. Install/uninstall should happen on the window's own thread.

#![cfg(windows)]

use std::ffi::{c_void, OsStr, OsString};
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::UI::Shell::{
    DefSubclassProc, DragAcceptFiles, DragFinish, DragQueryFileW, RemoveWindowSubclass,
    SetWindowSubclass, HDROP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    IsWindow, PostMessageW, FAPPCOMMAND_MASK, WM_APPCOMMAND, WM_COPYDATA, WM_DROPFILES, WM_HOTKEY,
    WM_NCDESTROY, WM_NULL,
};

use crate::desktop_core::{self, OpenRequest, MAX_HANDOFF_BYTES};

/// `dwData` tag for a `NOVA-OPEN/1` handoff payload ("NOVA", little-endian).
pub const COPYDATA_TAG_OPEN: usize = 0x4E4F_5641;
/// Bounded event queue. A full queue rejects an open handoff instead of
/// silently dropping it or blocking the UI thread.
pub const MESSAGE_QUEUE_CAPACITY: usize = 64;
/// Bounds for `WM_DROPFILES` enumeration.
pub const MAX_DROP_FILES: u32 = 256;
pub const MAX_DROP_PATH_CHARS: usize = 32 * 1024;

// `APPCOMMAND_*` codes (not exported by windows-rs 0.62).
const APPCOMMAND_VOLUME_MUTE: u16 = 8;
const APPCOMMAND_VOLUME_DOWN: u16 = 9;
const APPCOMMAND_VOLUME_UP: u16 = 10;
const APPCOMMAND_MEDIA_NEXTTRACK: u16 = 11;
const APPCOMMAND_MEDIA_PREVIOUSTRACK: u16 = 12;
const APPCOMMAND_MEDIA_STOP: u16 = 13;
const APPCOMMAND_MEDIA_PLAY_PAUSE: u16 = 14;
const APPCOMMAND_MEDIA_PLAY: u16 = 46;
const APPCOMMAND_MEDIA_PAUSE: u16 = 47;

/// A transport action derived from `WM_APPCOMMAND` or `WM_HOTKEY`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaAction {
    PlayPause,
    Play,
    Pause,
    Stop,
    Next,
    Previous,
    VolumeUp,
    VolumeDown,
    Mute,
    /// `WM_HOTKEY` id registered by the application.
    Hotkey(i32),
}

/// One validated message from the bridge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowMessage {
    /// A tagged, size-checked `NOVA-OPEN/1` single-instance handoff.
    Open(Vec<OpenRequest>),
    /// A media transport command.
    Media(MediaAction),
    /// Absolute paths from a `WM_DROPFILES` message.
    DropFiles(Vec<PathBuf>),
}

struct ActiveBridge {
    // HWND is not Send; store the handle value and look the route up by the
    // unique subclass id, so a destroyed/reused HWND cannot misroute messages.
    hwnd: isize,
    sender: MessageSender,
}

static ACTIVE: Mutex<Vec<(usize, ActiveBridge)>> = Mutex::new(Vec::new());
static NEXT_ID: AtomicUsize = AtomicUsize::new(1);

fn active() -> MutexGuard<'static, Vec<(usize, ActiveBridge)>> {
    ACTIVE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Thread-safe sink for bridge events. Clones stop working when the bridge is
/// dropped. `try_send` is non-blocking so a full queue never freezes a thread.
#[derive(Clone)]
pub struct MessageSender {
    inner: Arc<Mutex<Option<SyncSender<WindowMessage>>>>,
    pending: Arc<std::sync::atomic::AtomicBool>,
}

impl MessageSender {
    pub fn try_send(&self, message: WindowMessage) -> Result<(), TrySendError<WindowMessage>> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(sender) => {
                let result = sender.try_send(message);
                if result.is_ok() {
                    self.pending.store(true, Ordering::Release);
                }
                result
            }
            None => Err(TrySendError::Disconnected(message)),
        }
    }

    fn stop(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        *guard = None;
    }

    pub fn has_pending(&self) -> bool {
        self.pending.load(Ordering::Acquire)
    }

    pub fn clear_pending(&self) {
        self.pending.store(false, Ordering::Release);
    }
}

/// Owns one `SetWindowSubclass` entry. Removal targets our unique id, so a
/// subclass installed later is never unwound by this drop.
pub struct MessageBridge {
    hwnd: HWND,
    id: usize,
    receiver: Receiver<WindowMessage>,
    sender: MessageSender,
}

impl MessageBridge {
    /// Subclass `hwnd` with an id-private procedure. Only one bridge per HWND.
    pub fn install(hwnd: HWND) -> io::Result<Self> {
        if unsafe { !IsWindow(Some(hwnd)).as_bool() } {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid window handle",
            ));
        }
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = sync_channel(MESSAGE_QUEUE_CAPACITY);
        let sender = MessageSender {
            inner: Arc::new(Mutex::new(Some(tx))),
            pending: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        {
            let mut slot = active();
            if slot.iter().any(|(_, state)| state.hwnd == hwnd.0 as isize) {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "a Win32 message bridge is already installed",
                ));
            }
            slot.push((
                id,
                ActiveBridge {
                    hwnd: hwnd.0 as isize,
                    sender: sender.clone(),
                },
            ));
        }
        let installed = unsafe { SetWindowSubclass(hwnd, Some(bridge_proc), id, hwnd.0 as usize) };
        if !installed.as_bool() {
            active().retain(|(entry, _)| *entry != id);
            sender.stop();
            return Err(io::Error::other("SetWindowSubclass failed"));
        }
        // WM_DROPFILES is only delivered after the window opts in.
        unsafe { DragAcceptFiles(hwnd, true) };

        Ok(Self {
            hwnd,
            id,
            receiver: rx,
            sender,
        })
    }

    /// Poll this in the UI loop with `try_recv`.
    pub fn receiver(&self) -> &Receiver<WindowMessage> {
        &self.receiver
    }

    /// A cloneable sender for injecting events from other threads.
    pub fn sender(&self) -> MessageSender {
        self.sender.clone()
    }

    pub fn has_pending(&self) -> bool {
        self.sender.has_pending()
    }

    pub fn clear_pending(&self) {
        self.sender.clear_pending();
    }
}

impl Drop for MessageBridge {
    fn drop(&mut self) {
        self.sender.stop();
        active().retain(|(entry, _)| *entry != self.id);
        unsafe {
            if IsWindow(Some(self.hwnd)).as_bool() {
                let _ = RemoveWindowSubclass(self.hwnd, Some(bridge_proc), self.id);
                DragAcceptFiles(self.hwnd, false);
            }
        }
    }
}

unsafe extern "system" fn bridge_proc(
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
    let handled = {
        let slot = active();
        slot.iter()
            .find(|(entry, state)| *entry == id && state.hwnd == hwnd.0 as isize)
            .and_then(|(_, state)| dispatch(hwnd, &state.sender, msg, wparam, lparam))
    };
    match handled {
        Some(result) => result,
        None => unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) },
    }
}

/// Return `Some(result)` only for a consumed message; `None` means chain.
fn dispatch(
    hwnd: HWND,
    sender: &MessageSender,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> Option<LRESULT> {
    let emit = |event| match sender.try_send(event) {
        Ok(()) => {
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            }
            true
        }
        Err(err) => {
            crate::diag::warn(format_args!("Win32 message was not queued: {err:?}"));
            false
        }
    };

    match msg {
        WM_COPYDATA => {
            if lparam.0 == 0 {
                return None;
            }
            // The sender owns this struct for the duration of SendMessageW.
            let data = unsafe { &*(lparam.0 as *const COPYDATASTRUCT) };
            if data.dwData != COPYDATA_TAG_OPEN {
                return None;
            }
            let len = data.cbData as usize;
            if !(4..=MAX_HANDOFF_BYTES + 4).contains(&len) || data.lpData.is_null() {
                return None;
            }
            let bytes = unsafe { std::slice::from_raw_parts(data.lpData as *const u8, len) };
            let requests = parse_copy_data(data.dwData, bytes)?;
            Some(LRESULT(emit(WindowMessage::Open(requests)) as isize))
        }
        WM_DROPFILES => {
            let hdrop = HDROP(lparam.0 as *mut c_void);
            if hdrop.is_invalid() {
                return None;
            }
            // HDROP stays valid until DragFinish, including on early returns.
            struct Finish(HDROP);
            impl Drop for Finish {
                fn drop(&mut self) {
                    unsafe { DragFinish(self.0) }
                }
            }
            let _finish = Finish(hdrop);
            let count = unsafe { DragQueryFileW(hdrop, u32::MAX, None) };
            if count == 0 || count > MAX_DROP_FILES {
                return None;
            }
            let mut names = Vec::new();
            for index in 0..count {
                let mut buffer = vec![0u16; MAX_DROP_PATH_CHARS + 1];
                let used = unsafe { DragQueryFileW(hdrop, index, Some(&mut buffer)) } as usize;
                if used == 0 || used > MAX_DROP_PATH_CHARS {
                    continue;
                }
                buffer.truncate(used);
                names.push(OsString::from_wide(&buffer));
            }
            let paths = parse_dropped_paths(names);
            if paths.is_empty() {
                return None;
            }
            emit(WindowMessage::DropFiles(paths));
            Some(LRESULT(0))
        }
        WM_APPCOMMAND => {
            let action = media_action(app_command_code(lparam))?;
            emit(WindowMessage::Media(action));
            Some(LRESULT(1))
        }
        WM_HOTKEY => {
            emit(WindowMessage::Media(MediaAction::Hotkey(wparam.0 as i32)));
            Some(LRESULT(0))
        }
        _ => None,
    }
}

/// Extract the `APPCOMMAND_*` code from `WM_APPCOMMAND`'s `lParam`.
pub fn app_command_code(lparam: LPARAM) -> u16 {
    ((lparam.0 as u64 >> 16) & !(FAPPCOMMAND_MASK as u64)) as u16
}

/// Map a media command code; other app commands are left for the previous proc.
pub fn media_action(code: u16) -> Option<MediaAction> {
    Some(match code {
        APPCOMMAND_MEDIA_PLAY_PAUSE => MediaAction::PlayPause,
        APPCOMMAND_MEDIA_PLAY => MediaAction::Play,
        APPCOMMAND_MEDIA_PAUSE => MediaAction::Pause,
        APPCOMMAND_MEDIA_STOP => MediaAction::Stop,
        APPCOMMAND_MEDIA_NEXTTRACK => MediaAction::Next,
        APPCOMMAND_MEDIA_PREVIOUSTRACK => MediaAction::Previous,
        APPCOMMAND_VOLUME_UP => MediaAction::VolumeUp,
        APPCOMMAND_VOLUME_DOWN => MediaAction::VolumeDown,
        APPCOMMAND_VOLUME_MUTE => MediaAction::Mute,
        _ => return None,
    })
}

/// Validate a `WM_COPYDATA` payload before the handoff decoder sees it.
pub fn parse_copy_data(tag: usize, bytes: &[u8]) -> Option<Vec<OpenRequest>> {
    if tag != COPYDATA_TAG_OPEN || !(4..=MAX_HANDOFF_BYTES + 4).contains(&bytes.len()) {
        return None;
    }
    desktop_core::decode_handoff(bytes).ok()
}

/// Bound and clean a dropped-path list. Files are never opened or executed here.
pub fn parse_dropped_paths<I, S>(names: I) -> Vec<PathBuf>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    names
        .into_iter()
        .take(MAX_DROP_FILES as usize)
        .map(|name| name.as_ref().to_os_string())
        .filter(|name| !name.is_empty() && name.as_encoded_bytes().len() <= MAX_DROP_PATH_CHARS * 2)
        .map(PathBuf::from)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn copy_data_accepts_encoded_handoff_and_rejects_bad_inputs() {
        let requests = crate::desktop_core::parse_argv([
            r"C:\Media\Movie.mkv",
            r"C:\媒体\clip 🎬.mkv",
            "https://example.test/v.mp4",
        ])
        .unwrap();
        let wire = crate::desktop_core::encode_handoff(&requests).unwrap();
        assert_eq!(
            parse_copy_data(COPYDATA_TAG_OPEN, &wire),
            Some(requests.clone())
        );

        assert_eq!(parse_copy_data(0, &wire), None);
        assert_eq!(parse_copy_data(COPYDATA_TAG_OPEN, &[]), None);
        assert_eq!(parse_copy_data(COPYDATA_TAG_OPEN, &wire[..3]), None);
        assert_eq!(
            parse_copy_data(COPYDATA_TAG_OPEN, &vec![0u8; MAX_HANDOFF_BYTES + 5]),
            None
        );
        let mut bad = wire.clone();
        bad[4] = b'X';
        assert_eq!(parse_copy_data(COPYDATA_TAG_OPEN, &bad), None);
    }

    #[test]
    fn copy_data_acknowledges_queued_opens_and_rejects_a_full_queue() {
        let requests = crate::desktop_core::parse_argv([r"C:\Media\Movie.mkv"]).unwrap();
        let wire = crate::desktop_core::encode_handoff(&requests).unwrap();
        let mut data = COPYDATASTRUCT {
            dwData: COPYDATA_TAG_OPEN,
            cbData: wire.len() as u32,
            lpData: wire.as_ptr() as *mut c_void,
        };
        let lparam = LPARAM(&mut data as *mut COPYDATASTRUCT as isize);
        let (tx, rx) = sync_channel(1);
        let sender = MessageSender {
            inner: Arc::new(Mutex::new(Some(tx))),
            pending: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };

        assert_eq!(
            dispatch(
                HWND(std::ptr::null_mut()),
                &sender,
                WM_COPYDATA,
                WPARAM(0),
                lparam
            ),
            Some(LRESULT(1))
        );
        assert_eq!(
            rx.try_recv().unwrap(),
            WindowMessage::Open(requests.clone())
        );
        sender
            .try_send(WindowMessage::Media(MediaAction::Next))
            .unwrap();
        assert_eq!(
            dispatch(
                HWND(std::ptr::null_mut()),
                &sender,
                WM_COPYDATA,
                WPARAM(0),
                lparam
            ),
            Some(LRESULT(0))
        );
        assert_eq!(
            rx.try_recv().unwrap(),
            WindowMessage::Media(MediaAction::Next)
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn dropped_paths_are_cleaned_and_bounded() {
        let paths = parse_dropped_paths([
            r"C:\Media\A.mkv",
            "",
            r"D:\B.mp4",
            &"x".repeat(MAX_DROP_PATH_CHARS * 2 + 1),
        ]);
        assert_eq!(
            paths,
            vec![PathBuf::from(r"C:\Media\A.mkv"), PathBuf::from(r"D:\B.mp4")]
        );

        let many = vec![r"C:\a.mp4"; MAX_DROP_FILES as usize + 10];
        assert_eq!(parse_dropped_paths(many).len(), MAX_DROP_FILES as usize);
    }

    #[test]
    fn app_command_codes_map_to_media_actions() {
        assert_eq!(
            media_action(app_command_code(LPARAM(14isize << 16))),
            Some(MediaAction::PlayPause)
        );
        // Device bits in the high word must not change the command code.
        assert_eq!(
            media_action(app_command_code(LPARAM((0xF000isize | 11) << 16))),
            Some(MediaAction::Next)
        );
        assert_eq!(media_action(46), Some(MediaAction::Play));
        assert_eq!(media_action(8), Some(MediaAction::Mute));
        assert_eq!(media_action(19), None);
    }
}

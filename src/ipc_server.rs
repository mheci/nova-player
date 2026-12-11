//! Local-only MPV-compatible JSON-RPC IPC server and client transport.
//!
//! - Windows: Win32 Named Pipe (`\\.\pipe\nova-player` by default) created with
//!   `PIPE_REJECT_REMOTE_CLIENTS` and overlapped I/O so `Drop` wakes and joins
//!   every worker thread cleanly without hanging.
//! - Non-Windows: Unix domain socket (`0600` owner-only permissions) in
//!   `$XDG_RUNTIME_DIR` (or temp dir fallback).
//!
//! Protocol parsing, validation, DoS bounds, and sensitive-data redaction live
//! in `nova_engine::ipc`. Raw URLs, magnet links, and credentials are never
//! written to diagnostics or error responses.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;

use nova_engine::ipc::{IpcRequest, IpcResponse, MAX_IPC_LINE_BYTES};

/// Default Windows Named Pipe endpoint.
#[cfg(windows)]
pub const DEFAULT_ENDPOINT: &str = r"\\.\pipe\nova-player";

/// Default Unix socket file name inside `$XDG_RUNTIME_DIR` / temp dir.
#[cfg(not(windows))]
pub const DEFAULT_SOCKET_FILENAME: &str = "nova-player.sock";

/// Callback invoked for each parsed [`IpcRequest`].
pub type IpcHandler = Arc<dyn Fn(IpcRequest) -> IpcResponse + Send + Sync + 'static>;

/// One request paired with its one-shot reply channel for [`IpcServer::start_with_channel`].
pub type IpcChannelMessage = (IpcRequest, mpsc::SyncSender<IpcResponse>);

/// Channel receiver yielding incoming [`IpcChannelMessage`] items.
pub type IpcChannelReceiver = mpsc::Receiver<IpcChannelMessage>;

/// Return the default local IPC endpoint for the current platform.
pub fn default_endpoint() -> String {
    #[cfg(windows)]
    {
        DEFAULT_ENDPOINT.to_owned()
    }
    #[cfg(not(windows))]
    {
        let dir = std::env::var_os("XDG_RUNTIME_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        dir.join(DEFAULT_SOCKET_FILENAME)
            .to_string_lossy()
            .into_owned()
    }
}

/// Validate an endpoint string before binding or connecting.
pub fn validate_endpoint(endpoint: &str) -> io::Result<()> {
    if endpoint.is_empty() || endpoint.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "IPC endpoint must be non-empty and contain no NUL bytes",
        ));
    }
    #[cfg(windows)]
    {
        let Some(suffix) = endpoint.strip_prefix(r"\\.\pipe\") else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                r"Windows IPC pipe name must start with \\.\pipe\",
            ));
        };
        if suffix.is_empty() || suffix.contains(['\\', '/']) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Windows IPC pipe suffix must be a non-empty local name",
            ));
        }
    }
    Ok(())
}

/// Running local-only IPC server. Stops cleanly and joins its listener and
/// active client threads on [`Drop`].
pub struct IpcServer {
    endpoint: String,
    shutdown: Arc<AtomicBool>,
    #[cfg(windows)]
    shutdown_event: Arc<win32_ipc::ShutdownEvent>,
    listener_thread: Option<JoinHandle<()>>,
}

impl IpcServer {
    /// Start the IPC server on `endpoint`, dispatching every valid JSON-RPC
    /// request line through `handler`.
    pub fn start<F>(endpoint: impl Into<String>, handler: F) -> io::Result<Self>
    where
        F: Fn(IpcRequest) -> IpcResponse + Send + Sync + 'static,
    {
        let endpoint = endpoint.into();
        validate_endpoint(&endpoint)?;
        let handler: IpcHandler = Arc::new(handler);
        let shutdown = Arc::new(AtomicBool::new(false));

        #[cfg(windows)]
        {
            let (shutdown_event, listener_thread) =
                win32_ipc::spawn_server(&endpoint, Arc::clone(&shutdown), handler)?;
            Ok(Self {
                endpoint,
                shutdown,
                shutdown_event,
                listener_thread: Some(listener_thread),
            })
        }
        #[cfg(not(windows))]
        {
            let listener_thread =
                unix_ipc::spawn_server(&endpoint, Arc::clone(&shutdown), handler)?;
            Ok(Self {
                endpoint,
                shutdown,
                listener_thread: Some(listener_thread),
            })
        }
    }

    /// Start the IPC server on [`default_endpoint`].
    pub fn start_default<F>(handler: F) -> io::Result<Self>
    where
        F: Fn(IpcRequest) -> IpcResponse + Send + Sync + 'static,
    {
        Self::start(default_endpoint(), handler)
    }

    /// Start the IPC server forwarding requests over an `mpsc` channel, paired
    /// with a one-shot response sender so a main UI loop can process commands
    /// deterministically.
    pub fn start_with_channel(
        endpoint: impl Into<String>,
    ) -> io::Result<(Self, IpcChannelReceiver)> {
        let (tx, rx) = mpsc::channel::<IpcChannelMessage>();
        let server = Self::start(endpoint, move |req| {
            let req_id = req.request_id;
            let (reply_tx, reply_rx) = mpsc::sync_channel(1);
            if tx.send((req, reply_tx)).is_err() {
                return IpcResponse::err(req_id, "IPC dispatcher unavailable");
            }
            match reply_rx.recv() {
                Ok(resp) => resp,
                Err(_) => IpcResponse::err(req_id, "IPC request cancelled"),
            }
        })?;
        Ok((server, rx))
    }

    /// Endpoint path or Windows pipe name this server listens on.
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Signal the server to stop accepting connections and join all threads.
    pub fn shutdown(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        #[cfg(windows)]
        self.shutdown_event.signal();
        #[cfg(not(windows))]
        unix_ipc::wake_listener(&self.endpoint);

        if let Some(handle) = self.listener_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Process a single raw line buffer through `nova_engine::ipc` and the handler,
/// returning a newline-terminated JSON response string.
fn dispatch_raw_line(raw: &[u8], handler: &IpcHandler) -> String {
    if raw.len() > MAX_IPC_LINE_BYTES {
        return IpcResponse::err(
            None,
            format!("IPC line exceeds max length ({MAX_IPC_LINE_BYTES} bytes)"),
        )
        .to_json_line();
    }
    let Ok(text) = std::str::from_utf8(raw) else {
        return IpcResponse::err(None, "invalid UTF-8 in IPC request").to_json_line();
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return IpcResponse::err(None, "empty IPC request").to_json_line();
    }
    match IpcRequest::parse_line(trimmed) {
        Ok(req) => handler(req).to_json_line(),
        Err(err) => IpcResponse::err(None, err.to_string()).to_json_line(),
    }
}

/// Synchronous local IPC client for CLI callers and loopback integration tests.
pub struct IpcClient {
    #[cfg(windows)]
    inner: win32_ipc::Win32PipeClient,
    #[cfg(not(windows))]
    inner: unix_ipc::UnixSocketClient,
}

impl IpcClient {
    /// Connect to a local Nova Player IPC server endpoint.
    pub fn connect(endpoint: &str) -> io::Result<Self> {
        validate_endpoint(endpoint)?;
        #[cfg(windows)]
        {
            Ok(Self {
                inner: win32_ipc::Win32PipeClient::connect(endpoint)?,
            })
        }
        #[cfg(not(windows))]
        {
            Ok(Self {
                inner: unix_ipc::UnixSocketClient::connect(endpoint)?,
            })
        }
    }

    /// Send a raw JSON line (appending `\n` if absent) and read one response line.
    pub fn send_raw_line(&mut self, line: &str) -> io::Result<String> {
        self.inner.send_raw_line(line)
    }

    /// Send a typed [`IpcRequest`] and parse the returned [`IpcResponse`].
    pub fn send_request(&mut self, req: &IpcRequest) -> io::Result<IpcResponse> {
        let reply = self.send_raw_line(&req.to_json_line())?;
        IpcResponse::parse_line(&reply)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))
    }
}

#[cfg(windows)]
mod win32_ipc {
    use std::ffi::c_void;
    use std::fs::{File, OpenOptions};
    use std::io::{self, BufRead, BufReader, Write};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use super::{dispatch_raw_line, IpcHandler};
    use nova_engine::ipc::MAX_IPC_LINE_BYTES;

    type Handle = *mut c_void;
    type Bool = i32;

    const INVALID_HANDLE_VALUE: Handle = (-1isize) as Handle;
    const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
    const PIPE_TYPE_BYTE: u32 = 0x0000_0000;
    const PIPE_READMODE_BYTE: u32 = 0x0000_0000;
    const PIPE_WAIT: u32 = 0x0000_0000;
    const PIPE_REJECT_REMOTE_CLIENTS: u32 = 0x0000_0008;
    const MAX_PIPE_INSTANCES: u32 = 16;
    const PIPE_BUFFER_BYTES: u32 = 64 * 1024;
    const DEFAULT_TIMEOUT_MS: u32 = 1_000;

    const ERROR_BROKEN_PIPE: u32 = 109;
    const ERROR_PIPE_BUSY: u32 = 231;
    const ERROR_NO_DATA: u32 = 232;
    const ERROR_PIPE_CONNECTED: u32 = 535;
    const ERROR_OPERATION_ABORTED: u32 = 995;
    const ERROR_IO_PENDING: u32 = 997;

    const WAIT_OBJECT_0: u32 = 0;
    const INFINITE: u32 = 0xFFFF_FFFF;

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        h_event: Handle,
    }

    impl Overlapped {
        fn with_event(h_event: Handle) -> Self {
            Self {
                internal: 0,
                internal_high: 0,
                offset: 0,
                offset_high: 0,
                h_event,
            }
        }
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateNamedPipeW(
            lp_name: *const u16,
            dw_open_mode: u32,
            dw_pipe_mode: u32,
            n_max_instances: u32,
            n_out_buffer_size: u32,
            n_in_buffer_size: u32,
            n_default_time_out: u32,
            lp_security_attributes: *mut c_void,
        ) -> Handle;
        fn ConnectNamedPipe(h_named_pipe: Handle, lp_overlapped: *mut Overlapped) -> Bool;
        fn DisconnectNamedPipe(h_named_pipe: Handle) -> Bool;
        fn FlushFileBuffers(h_file: Handle) -> Bool;
        fn ReadFile(
            h_file: Handle,
            lp_buffer: *mut c_void,
            n_number_of_bytes_to_read: u32,
            lp_number_of_bytes_read: *mut u32,
            lp_overlapped: *mut Overlapped,
        ) -> Bool;
        fn WriteFile(
            h_file: Handle,
            lp_buffer: *const c_void,
            n_number_of_bytes_to_write: u32,
            lp_number_of_bytes_written: *mut u32,
            lp_overlapped: *mut Overlapped,
        ) -> Bool;
        fn GetOverlappedResult(
            h_file: Handle,
            lp_overlapped: *const Overlapped,
            lp_number_of_bytes_transferred: *mut u32,
            b_wait: Bool,
        ) -> Bool;
        fn CancelIoEx(h_file: Handle, lp_overlapped: *const Overlapped) -> Bool;
        fn WaitNamedPipeW(lp_named_pipe_name: *const u16, n_time_out: u32) -> Bool;
        fn CreateEventW(
            lp_event_attributes: *mut c_void,
            b_manual_reset: Bool,
            b_initial_state: Bool,
            lp_name: *const u16,
        ) -> Handle;
        fn SetEvent(h_event: Handle) -> Bool;
        fn ResetEvent(h_event: Handle) -> Bool;
        fn WaitForMultipleObjects(
            n_count: u32,
            lp_handles: *const Handle,
            b_wait_all: Bool,
            dw_milliseconds: u32,
        ) -> u32;
        fn CloseHandle(h_object: Handle) -> Bool;
        fn GetLastError() -> u32;
    }

    fn to_wide_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Owned Win32 manual-reset event shared across server threads for clean shutdown.
    pub struct ShutdownEvent {
        handle: Handle,
    }

    // SAFETY: Win32 Event HANDLEs are thread-safe kernel objects that may be
    // waited on and signaled concurrently across threads; Drop closes the
    // handle only after the last Arc reference is released.
    unsafe impl Send for ShutdownEvent {}
    // SAFETY: Same kernel-object thread-safety guarantee as Send.
    unsafe impl Sync for ShutdownEvent {}

    impl ShutdownEvent {
        fn new() -> io::Result<Self> {
            // SAFETY: Null security attributes and null name create an unnamed
            // manual-reset event in the non-signaled state.
            let handle = unsafe { CreateEventW(std::ptr::null_mut(), 1, 0, std::ptr::null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { handle })
        }

        pub fn signal(&self) {
            // SAFETY: `self.handle` is a valid Win32 event handle owned by Self.
            unsafe {
                let _ = SetEvent(self.handle);
            }
        }

        fn raw(&self) -> Handle {
            self.handle
        }
    }

    impl Drop for ShutdownEvent {
        fn drop(&mut self) {
            // SAFETY: `self.handle` is valid and uniquely closed on final Drop.
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }

    struct OwnedHandle(Handle);

    // SAFETY: Transferring ownership of an unshared Win32 pipe/event HANDLE to
    // a single worker thread is sound in Win32.
    unsafe impl Send for OwnedHandle {}

    impl OwnedHandle {
        fn raw(&self) -> Handle {
            self.0
        }
    }

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                // SAFETY: Handle is valid and owned exclusively by this guard.
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    fn create_pipe_instance(wide_name: &[u16]) -> io::Result<OwnedHandle> {
        // SAFETY: `wide_name` is a valid NUL-terminated UTF-16 pipe name and all
        // flag values are documented Win32 Named Pipe constants.
        // `PIPE_REJECT_REMOTE_CLIENTS` enforces strictly local-machine connections.
        let handle = unsafe {
            CreateNamedPipeW(
                wide_name.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                MAX_PIPE_INSTANCES,
                PIPE_BUFFER_BYTES,
                PIPE_BUFFER_BYTES,
                DEFAULT_TIMEOUT_MS,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(OwnedHandle(handle))
    }

    fn create_io_event() -> io::Result<OwnedHandle> {
        // SAFETY: Unnamed manual-reset event initialized to non-signaled.
        let handle = unsafe { CreateEventW(std::ptr::null_mut(), 1, 0, std::ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(OwnedHandle(handle))
    }

    pub fn spawn_server(
        endpoint: &str,
        shutdown: Arc<AtomicBool>,
        handler: IpcHandler,
    ) -> io::Result<(Arc<ShutdownEvent>, JoinHandle<()>)> {
        let wide_name = to_wide_nul(endpoint);
        let shutdown_event = Arc::new(ShutdownEvent::new()?);
        // Bind the first pipe instance synchronously before returning so clients
        // connecting immediately after `IpcServer::start` never hit a startup race.
        let initial_pipe = create_pipe_instance(&wide_name)?;
        let shutdown_event_for_thread = Arc::clone(&shutdown_event);

        let listener_thread = thread::Builder::new()
            .name("nova-ipc-pipe".to_owned())
            .spawn(move || {
                run_listener(
                    wide_name,
                    initial_pipe,
                    shutdown,
                    shutdown_event_for_thread,
                    handler,
                );
            })?;

        Ok((shutdown_event, listener_thread))
    }

    fn run_listener(
        wide_name: Vec<u16>,
        initial_pipe: OwnedHandle,
        shutdown: Arc<AtomicBool>,
        shutdown_event: Arc<ShutdownEvent>,
        handler: IpcHandler,
    ) {
        let Ok(io_event) = create_io_event() else {
            return;
        };
        let mut next_pipe = Some(initial_pipe);
        let mut client_threads: Vec<JoinHandle<()>> = Vec::new();

        while !shutdown.load(Ordering::Acquire) {
            // Reap finished client threads so memory stays bounded over long sessions.
            client_threads.retain(|h| !h.is_finished());

            let pipe = match next_pipe.take() {
                Some(p) => p,
                None => match create_pipe_instance(&wide_name) {
                    Ok(p) => p,
                    Err(_) => {
                        if shutdown.load(Ordering::Acquire) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(20));
                        continue;
                    }
                },
            };

            // SAFETY: `io_event` is a valid manual-reset event owned by this thread.
            unsafe {
                let _ = ResetEvent(io_event.raw());
            }
            let mut overlapped = Overlapped::with_event(io_event.raw());
            // SAFETY: `pipe` is a valid overlapped Named Pipe handle and `overlapped`
            // stays pinned on the stack until the overlapped operation finishes or
            // is cancelled and drained below.
            let connected = unsafe { ConnectNamedPipe(pipe.raw(), &mut overlapped) };
            let accepted = if connected != 0 {
                true
            } else {
                // SAFETY: Reading the calling thread's last Win32 error code.
                match unsafe { GetLastError() } {
                    ERROR_PIPE_CONNECTED => true,
                    ERROR_IO_PENDING => {
                        let wait_handles = [io_event.raw(), shutdown_event.raw()];
                        // SAFETY: Both handles remain valid throughout the wait.
                        let wait = unsafe {
                            WaitForMultipleObjects(2, wait_handles.as_ptr(), 0, INFINITE)
                        };
                        if wait == WAIT_OBJECT_0 {
                            let mut transferred = 0u32;
                            // SAFETY: `io_event` signaled completion of `overlapped`.
                            unsafe {
                                GetOverlappedResult(pipe.raw(), &overlapped, &mut transferred, 0)
                                    != 0
                            }
                        } else {
                            // Shutdown signaled (or wait error): cancel pending accept
                            // and wait for cancellation to finish before freeing `overlapped`.
                            cancel_and_drain(pipe.raw(), &overlapped);
                            break;
                        }
                    }
                    _ => false,
                }
            };

            if !accepted || shutdown.load(Ordering::Acquire) {
                break;
            }

            // Immediately create the next listening instance before handling this
            // client so back-to-back clients never see ERROR_FILE_NOT_FOUND.
            next_pipe = create_pipe_instance(&wide_name).ok();

            let client_shutdown = Arc::clone(&shutdown);
            let client_event = Arc::clone(&shutdown_event);
            let client_handler = Arc::clone(&handler);
            if let Ok(handle) = thread::Builder::new()
                .name("nova-ipc-client".to_owned())
                .spawn(move || {
                    handle_client_pipe(pipe, client_shutdown, client_event, client_handler);
                })
            {
                client_threads.push(handle);
            }
        }

        // Drop any idle listening pipe before waiting on active clients.
        drop(next_pipe);
        for handle in client_threads {
            let _ = handle.join();
        }
    }

    fn cancel_and_drain(pipe: Handle, overlapped: &Overlapped) {
        let mut transferred = 0u32;
        // SAFETY: `pipe` and `overlapped` are valid; waiting on `GetOverlappedResult`
        // after `CancelIoEx` guarantees the kernel no longer references `overlapped`
        // before the caller's stack frame returns.
        unsafe {
            let _ = CancelIoEx(pipe, overlapped);
            let _ = GetOverlappedResult(pipe, overlapped, &mut transferred, 1);
        }
    }

    fn handle_client_pipe(
        pipe: OwnedHandle,
        shutdown: Arc<AtomicBool>,
        shutdown_event: Arc<ShutdownEvent>,
        handler: IpcHandler,
    ) {
        let Ok(io_event) = create_io_event() else {
            return;
        };
        let mut read_buf = [0u8; 4096];
        let mut line_buf: Vec<u8> = Vec::with_capacity(512);
        let mut discarding_oversize = false;

        while !shutdown.load(Ordering::Acquire) {
            let n = match overlapped_read(
                pipe.raw(),
                &mut read_buf,
                io_event.raw(),
                shutdown_event.raw(),
            ) {
                Ok(0) => break,
                Ok(n) => n,
                Err(_) => break,
            };

            for &byte in &read_buf[..n] {
                if byte == b'\n' {
                    let response = if discarding_oversize {
                        discarding_oversize = false;
                        line_buf.clear();
                        dispatch_raw_line(&vec![b'x'; MAX_IPC_LINE_BYTES + 1], &handler)
                    } else {
                        let resp = dispatch_raw_line(&line_buf, &handler);
                        line_buf.clear();
                        resp
                    };
                    if overlapped_write_all(
                        pipe.raw(),
                        response.as_bytes(),
                        io_event.raw(),
                        shutdown_event.raw(),
                    )
                    .is_err()
                    {
                        break;
                    }
                } else if !discarding_oversize {
                    if line_buf.len() < MAX_IPC_LINE_BYTES {
                        line_buf.push(byte);
                    } else {
                        discarding_oversize = true;
                        line_buf.clear();
                    }
                }
            }
        }

        // SAFETY: `pipe` is a valid server-side Named Pipe handle; flush and
        // disconnect before OwnedHandle closes it.
        unsafe {
            let _ = FlushFileBuffers(pipe.raw());
            let _ = DisconnectNamedPipe(pipe.raw());
        }
    }

    fn overlapped_read(
        pipe: Handle,
        buf: &mut [u8],
        io_event: Handle,
        shutdown_event: Handle,
    ) -> io::Result<usize> {
        // SAFETY: `io_event` is a valid manual-reset event.
        unsafe {
            let _ = ResetEvent(io_event);
        }
        let mut overlapped = Overlapped::with_event(io_event);
        let mut bytes_read = 0u32;
        // SAFETY: `buf` and `overlapped` stay valid on the stack until the
        // overlapped read completes or is cancelled and drained.
        let ok = unsafe {
            ReadFile(
                pipe,
                buf.as_mut_ptr().cast::<c_void>(),
                buf.len().min(u32::MAX as usize) as u32,
                &mut bytes_read,
                &mut overlapped,
            )
        };
        if ok != 0 {
            return Ok(bytes_read as usize);
        }
        // SAFETY: Reading the calling thread's last Win32 error code.
        let err = unsafe { GetLastError() };
        if err == ERROR_BROKEN_PIPE || err == ERROR_NO_DATA {
            return Ok(0);
        }
        if err != ERROR_IO_PENDING {
            return Err(io::Error::from_raw_os_error(err as i32));
        }

        let wait_handles = [io_event, shutdown_event];
        // SAFETY: Both event handles remain valid throughout the wait.
        let wait = unsafe { WaitForMultipleObjects(2, wait_handles.as_ptr(), 0, INFINITE) };
        if wait != WAIT_OBJECT_0 {
            cancel_and_drain(pipe, &overlapped);
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "IPC server shutting down",
            ));
        }
        // SAFETY: `io_event` signaled completion of the overlapped read.
        if unsafe { GetOverlappedResult(pipe, &overlapped, &mut bytes_read, 0) } == 0 {
            // SAFETY: Reading last Win32 error code.
            let done_err = unsafe { GetLastError() };
            if done_err == ERROR_BROKEN_PIPE
                || done_err == ERROR_NO_DATA
                || done_err == ERROR_OPERATION_ABORTED
            {
                return Ok(0);
            }
            return Err(io::Error::from_raw_os_error(done_err as i32));
        }
        Ok(bytes_read as usize)
    }

    fn overlapped_write_all(
        pipe: Handle,
        mut data: &[u8],
        io_event: Handle,
        shutdown_event: Handle,
    ) -> io::Result<()> {
        while !data.is_empty() {
            // SAFETY: `io_event` is a valid manual-reset event.
            unsafe {
                let _ = ResetEvent(io_event);
            }
            let mut overlapped = Overlapped::with_event(io_event);
            let mut written = 0u32;
            // SAFETY: `data` and `overlapped` remain live until the write
            // completes or is cancelled and drained.
            let ok = unsafe {
                WriteFile(
                    pipe,
                    data.as_ptr().cast::<c_void>(),
                    data.len().min(u32::MAX as usize) as u32,
                    &mut written,
                    &mut overlapped,
                )
            };
            let n = if ok != 0 {
                written as usize
            } else {
                // SAFETY: Reading last Win32 error code.
                let err = unsafe { GetLastError() };
                if err != ERROR_IO_PENDING {
                    return Err(io::Error::from_raw_os_error(err as i32));
                }
                let wait_handles = [io_event, shutdown_event];
                // SAFETY: Both event handles remain valid throughout the wait.
                let wait = unsafe { WaitForMultipleObjects(2, wait_handles.as_ptr(), 0, INFINITE) };
                if wait != WAIT_OBJECT_0 {
                    cancel_and_drain(pipe, &overlapped);
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "IPC server shutting down",
                    ));
                }
                // SAFETY: `io_event` signaled completion of the overlapped write.
                if unsafe { GetOverlappedResult(pipe, &overlapped, &mut written, 0) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                written as usize
            };
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "failed to write to IPC pipe",
                ));
            }
            data = &data[n..];
        }
        Ok(())
    }

    pub struct Win32PipeClient {
        reader: BufReader<File>,
    }

    impl Win32PipeClient {
        pub fn connect(endpoint: &str) -> io::Result<Self> {
            let wide = to_wide_nul(endpoint);
            for _ in 0..20 {
                match OpenOptions::new().read(true).write(true).open(endpoint) {
                    Ok(file) => {
                        return Ok(Self {
                            reader: BufReader::new(file),
                        });
                    }
                    Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                        // SAFETY: `wide` is a valid NUL-terminated UTF-16 pipe name.
                        unsafe {
                            let _ = WaitNamedPipeW(wide.as_ptr(), 250);
                        }
                    }
                    Err(err) => return Err(err),
                }
            }
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for busy IPC pipe",
            ))
        }

        pub fn send_raw_line(&mut self, line: &str) -> io::Result<String> {
            {
                let file = self.reader.get_mut();
                file.write_all(line.as_bytes())?;
                if !line.ends_with('\n') {
                    file.write_all(b"\n")?;
                }
                file.flush()?;
            }
            let mut reply = String::new();
            let n = self.reader.read_line(&mut reply)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "IPC server closed connection",
                ));
            }
            Ok(reply)
        }
    }
}

#[cfg(not(windows))]
mod unix_ipc {
    use std::fs::{self, Permissions};
    use std::io::{self, BufRead, BufReader, Read, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use super::{dispatch_raw_line, IpcHandler};
    use nova_engine::ipc::MAX_IPC_LINE_BYTES;

    pub fn spawn_server(
        endpoint: &str,
        shutdown: Arc<AtomicBool>,
        handler: IpcHandler,
    ) -> io::Result<JoinHandle<()>> {
        let path = PathBuf::from(endpoint);
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        // Clean up a stale socket only if no active process is listening on it.
        if path.exists() {
            if UnixStream::connect(&path).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "IPC socket is already active",
                ));
            }
            let _ = fs::remove_file(&path);
        }

        let listener = UnixListener::bind(&path)?;
        // Enforce owner-only 0600 permissions for local-only security.
        fs::set_permissions(&path, Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;

        thread::Builder::new()
            .name("nova-ipc-unix".to_owned())
            .spawn(move || {
                run_listener(path, listener, shutdown, handler);
            })
    }

    pub fn wake_listener(endpoint: &str) {
        let _ = UnixStream::connect(endpoint);
    }

    fn run_listener(
        path: PathBuf,
        listener: UnixListener,
        shutdown: Arc<AtomicBool>,
        handler: IpcHandler,
    ) {
        let mut client_threads: Vec<JoinHandle<()>> = Vec::new();
        while !shutdown.load(Ordering::Acquire) {
            client_threads.retain(|h| !h.is_finished());
            match listener.accept() {
                Ok((stream, _)) => {
                    if shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    let client_shutdown = Arc::clone(&shutdown);
                    let client_handler = Arc::clone(&handler);
                    if let Ok(handle) = thread::Builder::new()
                        .name("nova-ipc-client".to_owned())
                        .spawn(move || {
                            handle_client_stream(stream, client_shutdown, client_handler);
                        })
                    {
                        client_threads.push(handle);
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(15));
                }
                Err(_) => {
                    if shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            }
        }
        drop(listener);
        let _ = remove_socket_if_present(&path);
        for handle in client_threads {
            let _ = handle.join();
        }
    }

    fn remove_socket_if_present(path: &Path) -> io::Result<()> {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }

    fn handle_client_stream(
        mut stream: UnixStream,
        shutdown: Arc<AtomicBool>,
        handler: IpcHandler,
    ) {
        let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
        let mut read_buf = [0u8; 4096];
        let mut line_buf: Vec<u8> = Vec::with_capacity(512);
        let mut discarding_oversize = false;

        while !shutdown.load(Ordering::Acquire) {
            let n = match stream.read(&mut read_buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(_) => break,
            };

            for &byte in &read_buf[..n] {
                if byte == b'\n' {
                    let response = if discarding_oversize {
                        discarding_oversize = false;
                        line_buf.clear();
                        dispatch_raw_line(&vec![b'x'; MAX_IPC_LINE_BYTES + 1], &handler)
                    } else {
                        let resp = dispatch_raw_line(&line_buf, &handler);
                        line_buf.clear();
                        resp
                    };
                    if stream.write_all(response.as_bytes()).is_err() || stream.flush().is_err() {
                        return;
                    }
                } else if !discarding_oversize {
                    if line_buf.len() < MAX_IPC_LINE_BYTES {
                        line_buf.push(byte);
                    } else {
                        discarding_oversize = true;
                        line_buf.clear();
                    }
                }
            }
        }
    }

    pub struct UnixSocketClient {
        reader: BufReader<UnixStream>,
    }

    impl UnixSocketClient {
        pub fn connect(endpoint: &str) -> io::Result<Self> {
            let stream = UnixStream::connect(endpoint)?;
            stream.set_read_timeout(Some(Duration::from_secs(5)))?;
            stream.set_write_timeout(Some(Duration::from_secs(5)))?;
            Ok(Self {
                reader: BufReader::new(stream),
            })
        }

        pub fn send_raw_line(&mut self, line: &str) -> io::Result<String> {
            {
                let stream = self.reader.get_mut();
                stream.write_all(line.as_bytes())?;
                if !line.ends_with('\n') {
                    stream.write_all(b"\n")?;
                }
                stream.flush()?;
            }
            let mut reply = String::new();
            let n = self.reader.read_line(&mut reply)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "IPC server closed connection",
                ));
            }
            Ok(reply)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_validation_enforces_local_namespace() {
        assert!(validate_endpoint("").is_err());
        assert!(validate_endpoint("bad\0name").is_err());
        #[cfg(windows)]
        {
            assert!(validate_endpoint(r"\\.\pipe\nova-player").is_ok());
            assert!(validate_endpoint(r"\\remotehost\pipe\nova-player").is_err());
            assert!(validate_endpoint(r"\\.\pipe\").is_err());
            assert!(validate_endpoint(r"\\.\pipe\sub\path").is_err());
        }
        #[cfg(not(windows))]
        {
            assert!(validate_endpoint("/tmp/nova-player-test.sock").is_ok());
        }
    }
}

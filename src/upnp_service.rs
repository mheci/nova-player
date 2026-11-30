//! UI-free UPnP orchestrator: one worker owns discovery, description fetching
//! and ContentDirectory paging; callers only submit commands and drain events.
//!
//! The network seams are exactly the traits from [`net_upnp_fetch`] and
//! [`net_upnp_browse`], plus [`DeviceDiscovery`] for SSDP, so hosts and tests can
//! inject fakes. No GPUI type, live socket or SOAP client is created here unless
//! [`UpnpService::with_real_transports`] is chosen. Tokens are supplied by the
//! caller and echoed on every event; a newer command for the same stage, or an
//! explicit [`Command::Cancel`], makes older results stale immediately (without
//! waiting for the command to travel through the bounded queue).

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::mpsc::{
    self, sync_channel, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError,
};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::net_upnp::{
    DeviceDescription, DiscoveredDevice, SearchTarget, UpnpController, UpnpError, UpnpErrorKind,
};
use crate::net_upnp_browse::{
    parse_content_directory, BrowseError, BrowseErrorKind, BrowseLimits, BrowsePage,
    ContentDirectoryService, ContentDirectoryTransport, SoapRequest, SoapResponse, UpnpBrowser,
    UreqSoapTransport, DEFAULT_PAGE_SIZE,
};
use crate::net_upnp_fetch::{
    fetch_description, DescriptionRequest, DescriptionResponse, DescriptionTransport, FetchError,
    FetchErrorKind, UreqTransport,
};

/// Queued, not-yet-started commands. `submit` never blocks.
pub const COMMAND_CAPACITY: usize = 16;
/// Buffered events. Slow consumers lose events rather than block the worker.
pub const EVENT_CAPACITY: usize = 64;
/// Devices retained in one browsing session.
pub const MAX_DEVICES: usize = 64;
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(2);

/// Caller-owned correlation token. The host can reuse the ids it already gives
/// [`crate::ui_upnp_browser::UpnpBrowserEvent`] by passing `RequestId::get()`
/// through `RequestId::new` and mapping returned ids back the same way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RequestId(u64);

impl RequestId {
    pub fn new(value: u64) -> Self {
        Self(value)
    }

    pub fn get(self) -> u64 {
        self.0
    }
}

impl From<u64> for RequestId {
    fn from(value: u64) -> Self {
        Self(value)
    }
}

impl From<RequestId> for u64 {
    fn from(id: RequestId) -> Self {
        id.0
    }
}

/// SSDP seam. The real implementation is a short-lived [`UpnpController`].
pub trait DeviceDiscovery: Send + Sync {
    fn discover(&self, target: SearchTarget) -> Result<Vec<DiscoveredDevice>, UpnpError>;
}

/// Real SSDP discovery. One bounded M-SEARCH per call; no state is retained.
#[derive(Debug, Clone, Copy)]
pub struct SsdpDiscovery {
    pub timeout: Duration,
}

impl Default for SsdpDiscovery {
    fn default() -> Self {
        Self {
            timeout: DISCOVERY_TIMEOUT,
        }
    }
}

impl DeviceDiscovery for SsdpDiscovery {
    fn discover(&self, target: SearchTarget) -> Result<Vec<DiscoveredDevice>, UpnpError> {
        UpnpController::new(self.timeout)?.discover(target)
    }
}

/// Worker timing and retry policy. Backoff is disabled by setting both
/// durations to zero; tests do this to stay deterministic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    pub discovery_timeout: Duration,
    pub network_timeout: Duration,
    pub max_retries: u32,
    pub backoff: Duration,
    pub backoff_cap: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            discovery_timeout: DISCOVERY_TIMEOUT,
            network_timeout: Duration::from_secs(5),
            max_retries: 2,
            backoff: Duration::from_millis(25),
            backoff_cap: Duration::from_millis(200),
        }
    }
}

/// Fixed failure categories; messages are transport-provided static text, no
/// LOCATION, SOAP body or server content is copied into them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    Discovery,
    Description,
    Browse,
    NoDevice,
    /// Internal only: never emitted as an [`UpnpServiceEvent::Failed`].
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub kind: FailureKind,
    pub message: String,
    transient: bool,
}

impl Failure {
    fn new(kind: FailureKind, message: impl Into<String>, transient: bool) -> Self {
        Self {
            kind,
            message: message.into(),
            transient,
        }
    }

    fn cancelled() -> Self {
        Self::new(FailureKind::Cancelled, "request was cancelled", false)
    }

    pub fn is_transient(&self) -> bool {
        self.transient
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Failure {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressStage {
    Discovering,
    FetchingDescription,
    Browsing,
    Retrying { attempt: u32 },
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpnpServiceEvent {
    /// A deduplicated snapshot of every device seen in this session.
    Devices {
        token: RequestId,
        devices: Vec<DiscoveredDevice>,
    },
    /// Description plus the ContentDirectory service used by later browses.
    DescriptionReady {
        token: RequestId,
        description: DeviceDescription,
        service: ContentDirectoryService,
    },
    Entries {
        token: RequestId,
        object_id: String,
        page: BrowsePage,
    },
    Failed {
        token: RequestId,
        failure: Failure,
    },
    Progress {
        token: RequestId,
        stage: ProgressStage,
    },
}

#[derive(Debug, Clone)]
pub enum Command {
    Discover {
        token: RequestId,
        target: SearchTarget,
    },
    FetchDescription {
        token: RequestId,
        device: DiscoveredDevice,
    },
    Browse {
        token: RequestId,
        object_id: String,
        start: u32,
    },
    Cancel {
        token: RequestId,
    },
    Shutdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitError {
    QueueFull,
    Shutdown,
}

impl fmt::Display for SubmitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::QueueFull => "UPnP command queue is full",
            Self::Shutdown => "UPnP service is shut down",
        })
    }
}

impl std::error::Error for SubmitError {}

/// The three stages a command can supersede. Keeping the key set fixed bounds
/// the coordinator regardless of how many devices or objects are visited.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Key {
    Discover,
    Description,
    Browse,
}

#[derive(Default)]
struct Coordinator {
    active: Mutex<HashMap<Key, RequestId>>,
}

impl Coordinator {
    fn lock(&self) -> MutexGuard<'_, HashMap<Key, RequestId>> {
        self.active
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn claim(&self, key: Key, token: RequestId) {
        self.lock().insert(key, token);
    }

    /// Cancelling removes the token from every stage immediately, so an
    /// in-flight operation sees itself as stale between two network calls.
    fn cancel(&self, token: RequestId) {
        self.lock().retain(|_, current| *current != token);
    }

    fn is_current(&self, key: Key, token: RequestId) -> bool {
        self.lock().get(&key) == Some(&token)
    }

    fn clear(&self) {
        self.lock().clear();
    }
}

/// One validated description response replayed to `fetch_description`, which
/// keeps all status/header/XML checks in one place and fetches only once.
struct CachedDescription(DescriptionResponse);

impl DescriptionTransport for CachedDescription {
    fn get(
        &self,
        _request: &DescriptionRequest<'_>,
        _deadline: Instant,
    ) -> Result<DescriptionResponse, FetchError> {
        Ok(self.0.clone())
    }
}

struct SharedSoap(Arc<dyn ContentDirectoryTransport + Send + Sync>);

impl ContentDirectoryTransport for SharedSoap {
    fn post(&self, request: &SoapRequest, deadline: Instant) -> Result<SoapResponse, BrowseError> {
        self.0.post(request, deadline)
    }
}

struct WorkerCtx {
    discovery: Arc<dyn DeviceDiscovery>,
    fetch: Arc<dyn DescriptionTransport + Send + Sync>,
    browse: Arc<dyn ContentDirectoryTransport + Send + Sync>,
    events: SyncSender<UpnpServiceEvent>,
    coordinator: Arc<Coordinator>,
    options: Options,
    devices: Vec<DiscoveredDevice>,
    service: Option<ContentDirectoryService>,
}

impl WorkerCtx {
    fn emit(&self, event: UpnpServiceEvent) {
        let _ = self.events.try_send(event);
    }

    fn progress(&self, token: RequestId, stage: ProgressStage) {
        self.emit(UpnpServiceEvent::Progress { token, stage });
    }

    fn current(&self, key: Key, token: RequestId) -> bool {
        self.coordinator.is_current(key, token)
    }

    fn discover(&mut self, token: RequestId, target: SearchTarget) {
        self.progress(token, ProgressStage::Discovering);
        let found = match retry(self, Key::Discover, token, || {
            self.discovery.discover(target).map_err(|error| {
                Failure::new(
                    FailureKind::Discovery,
                    error.message,
                    error.kind == UpnpErrorKind::Socket,
                )
            })
        }) {
            Ok(found) => found,
            Err(failure) => {
                self.fail(token, failure);
                return;
            }
        };
        if !self.current(Key::Discover, token) {
            return;
        }
        let mut seen: HashSet<String> = self
            .devices
            .iter()
            .map(|device| device.usn.clone())
            .collect();
        for device in found {
            // shortcut: a full registry keeps known devices; restart the
            // service when devices must be forgotten without a process exit.
            if self.devices.len() >= MAX_DEVICES {
                break;
            }
            if seen.insert(device.usn.clone()) {
                self.devices.push(device);
            }
        }
        self.emit(UpnpServiceEvent::Devices {
            token,
            devices: self.devices.clone(),
        });
        self.progress(token, ProgressStage::Done);
    }

    fn fetch_description(&mut self, token: RequestId, device: DiscoveredDevice) {
        self.progress(token, ProgressStage::FetchingDescription);
        let (description, service) = match retry(self, Key::Description, token, || {
            let deadline = Instant::now() + self.options.network_timeout;
            let request = DescriptionRequest {
                location: &device.location,
                peer: None,
            };
            let response = self
                .fetch
                .get(&request, deadline)
                .map_err(|error| description_failure(&error))?;
            let cached = CachedDescription(response);
            let description = fetch_description(&request, &cached)
                .map_err(|error| description_failure(&error))?;
            let xml = std::str::from_utf8(&cached.0.body).map_err(|_| {
                Failure::new(
                    FailureKind::Description,
                    "UPnP device description is not UTF-8",
                    false,
                )
            })?;
            let service = parse_content_directory(xml, &device.location)
                .map_err(|error| parse_failure(FailureKind::Description, &error))?;
            Ok((description, service))
        }) {
            Ok(pair) => pair,
            Err(failure) => {
                self.fail(token, failure);
                return;
            }
        };
        if !self.current(Key::Description, token) {
            return;
        }
        self.service = Some(service.clone());
        self.emit(UpnpServiceEvent::DescriptionReady {
            token,
            description,
            service,
        });
        self.progress(token, ProgressStage::Done);
    }

    fn browse(&mut self, token: RequestId, object_id: String, start: u32) {
        self.progress(token, ProgressStage::Browsing);
        let page = match retry(self, Key::Browse, token, || {
            let service = self.service.as_ref().ok_or_else(|| {
                Failure::new(
                    FailureKind::NoDevice,
                    "no device description is loaded",
                    false,
                )
            })?;
            let browser = UpnpBrowser::with_limits(
                service.clone(),
                SharedSoap(Arc::clone(&self.browse)),
                BrowseLimits::default(),
            );
            let deadline = Instant::now() + self.options.network_timeout;
            browser
                .browse_page_at(&object_id, start, DEFAULT_PAGE_SIZE, deadline)
                .map_err(|error| parse_failure(FailureKind::Browse, &error))
        }) {
            Ok(page) => page,
            Err(failure) => {
                self.fail(token, failure);
                return;
            }
        };
        if !self.current(Key::Browse, token) {
            return;
        }
        self.emit(UpnpServiceEvent::Entries {
            token,
            object_id,
            page,
        });
        self.progress(token, ProgressStage::Done);
    }

    fn fail(&self, token: RequestId, failure: Failure) {
        if failure.kind != FailureKind::Cancelled && self.current(failure_key(failure.kind), token)
        {
            self.emit(UpnpServiceEvent::Failed { token, failure });
        }
    }
}

fn failure_key(kind: FailureKind) -> Key {
    match kind {
        FailureKind::Discovery => Key::Discover,
        FailureKind::Description => Key::Description,
        _ => Key::Browse,
    }
}

fn description_failure(error: &FetchError) -> Failure {
    let transient = matches!(
        error.kind,
        FetchErrorKind::Transport | FetchErrorKind::Timeout
    );
    Failure::new(FailureKind::Description, error.message, transient)
}

fn parse_failure(kind: FailureKind, error: &BrowseError) -> Failure {
    let transient = matches!(
        error.kind,
        BrowseErrorKind::Transport | BrowseErrorKind::Timeout
    );
    Failure::new(kind, error.message, transient)
}

fn backoff(attempt: u32, base: Duration, cap: Duration) -> Duration {
    base.saturating_mul(1u32 << attempt.min(8)).min(cap)
}

/// Retry only transient failures, and check the token before every attempt so
/// cancellation takes effect even while the worker is between network calls.
fn retry<T>(
    ctx: &WorkerCtx,
    key: Key,
    token: RequestId,
    mut operation: impl FnMut() -> Result<T, Failure>,
) -> Result<T, Failure> {
    let mut attempt = 0;
    loop {
        if !ctx.current(key, token) {
            return Err(Failure::cancelled());
        }
        match operation() {
            Ok(value) => return Ok(value),
            Err(failure) => {
                if failure.kind == FailureKind::Cancelled
                    || !failure.is_transient()
                    || attempt >= ctx.options.max_retries
                {
                    return Err(failure);
                }
                attempt += 1;
                ctx.progress(token, ProgressStage::Retrying { attempt });
                thread::sleep(backoff(
                    attempt,
                    ctx.options.backoff,
                    ctx.options.backoff_cap,
                ));
            }
        }
    }
}

fn run(mut ctx: WorkerCtx, commands: Receiver<Command>) {
    loop {
        match commands.recv() {
            Ok(Command::Discover { token, target }) => ctx.discover(token, target),
            Ok(Command::FetchDescription { token, device }) => ctx.fetch_description(token, device),
            Ok(Command::Browse {
                token,
                object_id,
                start,
            }) => ctx.browse(token, object_id, start),
            Ok(Command::Cancel { token }) => ctx.coordinator.cancel(token),
            Ok(Command::Shutdown) | Err(_) => {
                ctx.coordinator.clear();
                break;
            }
        }
    }
}

/// Owns the worker thread. Dropping it requests shutdown and joins.
pub struct UpnpService {
    commands: Option<SyncSender<Command>>,
    coordinator: Arc<Coordinator>,
    events: Receiver<UpnpServiceEvent>,
    worker: Option<JoinHandle<()>>,
}

impl UpnpService {
    pub fn new(
        discovery: Arc<dyn DeviceDiscovery>,
        fetch: Arc<dyn DescriptionTransport + Send + Sync>,
        browse: Arc<dyn ContentDirectoryTransport + Send + Sync>,
    ) -> Self {
        Self::with_options(discovery, fetch, browse, Options::default())
    }

    pub fn with_options(
        discovery: Arc<dyn DeviceDiscovery>,
        fetch: Arc<dyn DescriptionTransport + Send + Sync>,
        browse: Arc<dyn ContentDirectoryTransport + Send + Sync>,
        options: Options,
    ) -> Self {
        let (command_tx, command_rx) = sync_channel(COMMAND_CAPACITY);
        let (event_tx, event_rx) = sync_channel(EVENT_CAPACITY);
        let coordinator = Arc::new(Coordinator::default());
        let ctx = WorkerCtx {
            discovery,
            fetch,
            browse,
            events: event_tx,
            coordinator: Arc::clone(&coordinator),
            options,
            devices: Vec::new(),
            service: None,
        };
        let worker = thread::Builder::new()
            .name("nova-upnp".into())
            .spawn(move || run(ctx, command_rx))
            .expect("spawn UPnP worker");
        Self {
            commands: Some(command_tx),
            coordinator,
            events: event_rx,
            worker: Some(worker),
        }
    }

    /// Production wiring: SSDP, a pinned HTTP GET and unredirected SOAP POSTs.
    pub fn with_real_transports(options: Options) -> Self {
        Self::with_options(
            Arc::new(SsdpDiscovery {
                timeout: options.discovery_timeout,
            }),
            Arc::new(UreqTransport),
            Arc::new(UreqSoapTransport),
            options,
        )
    }

    fn submit(&self, key: Key, token: RequestId, command: Command) -> Result<(), SubmitError> {
        self.coordinator.claim(key, token);
        let result = match self.commands.as_ref() {
            None => Err(TrySendError::Disconnected(command)),
            Some(sender) => sender.try_send(command),
        };
        if result.is_err() {
            self.coordinator.cancel(token);
        }
        result.map_err(|error| match error {
            TrySendError::Full(_) => SubmitError::QueueFull,
            TrySendError::Disconnected(_) => SubmitError::Shutdown,
        })
    }

    pub fn discover(&self, token: RequestId, target: SearchTarget) -> Result<(), SubmitError> {
        self.submit(Key::Discover, token, Command::Discover { token, target })
    }

    pub fn fetch_description(
        &self,
        token: RequestId,
        device: DiscoveredDevice,
    ) -> Result<(), SubmitError> {
        self.submit(
            Key::Description,
            token,
            Command::FetchDescription { token, device },
        )
    }

    pub fn browse(
        &self,
        token: RequestId,
        object_id: String,
        start: u32,
    ) -> Result<(), SubmitError> {
        self.submit(
            Key::Browse,
            token,
            Command::Browse {
                token,
                object_id,
                start,
            },
        )
    }

    /// Invalidate a token immediately; a queued copy of the command is best
    /// effort, the shared coordinator is what stops in-flight work.
    pub fn cancel(&self, token: RequestId) {
        self.coordinator.cancel(token);
        if let Some(sender) = self.commands.as_ref() {
            let _ = sender.try_send(Command::Cancel { token });
        }
    }

    pub fn recv(&self) -> Result<UpnpServiceEvent, mpsc::RecvError> {
        self.events.recv()
    }

    pub fn try_recv(&self) -> Result<UpnpServiceEvent, TryRecvError> {
        self.events.try_recv()
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Result<UpnpServiceEvent, RecvTimeoutError> {
        self.events.recv_timeout(timeout)
    }

    /// Stop accepting work and join the worker. Idempotent.
    pub fn shutdown(&mut self) {
        if let Some(commands) = self.commands.take() {
            let _ = commands.send(Command::Shutdown);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for UpnpService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    const LOCATION: &str = "http://192.0.2.10:80/desc.xml";
    const ST: &str = "urn:schemas-upnp-org:device:MediaServer:1";
    const DESCRIPTION: &str = concat!(
        r#"<?xml version="1.0"?><root xmlns="urn:schemas-upnp-org:device-1-0">"#,
        r#"<URLBase>http://192.0.2.10:80/</URLBase><device>"#,
        r#"<deviceType>urn:schemas-upnp-org:device:MediaServer:1</deviceType>"#,
        r#"<friendlyName>Living Room</friendlyName><UDN>uuid:abc</UDN>"#,
        r#"<serviceList><service>"#,
        r#"<serviceType>urn:schemas-upnp-org:service:ContentDirectory:1</serviceType>"#,
        r#"<controlURL>/upnp/control/cd</controlURL>"#,
        r#"<eventSubURL>./upnp/event/cd</eventSubURL>"#,
        r#"</service></serviceList></device></root>"#
    );

    fn device(usn: &str, location: &str) -> DiscoveredDevice {
        DiscoveredDevice {
            location: location.to_owned(),
            usn: usn.to_owned(),
            search_target: ST.to_owned(),
        }
    }

    fn description_response() -> DescriptionResponse {
        DescriptionResponse {
            status: 200,
            headers: vec![("content-type".into(), "text/xml; charset=utf-8".into())],
            body: DESCRIPTION.as_bytes().to_vec(),
        }
    }

    fn escape_xml(text: &str) -> String {
        text.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    }

    fn soap_page(ids: &[&str], number: usize, total: usize, update: u32) -> String {
        let entries = ids
            .iter()
            .map(|id| {
                format!(
                    concat!(
                        r#"<item id="{id}" parentID="0"><dc:title>{id}</dc:title>"#,
                        r#"<upnp:class>object.item</upnp:class>"#,
                        r#"<res protocolInfo="http-get:*:video/mp4:*" "#,
                        r#"url="http://192.0.2.10:80/media/{id}.mp4"/></item>"#
                    ),
                    id = id
                )
            })
            .collect::<String>();
        let didl = format!(
            concat!(
                r#"<DIDL-Lite xmlns="{didl_ns}" xmlns:dc="{dc_ns}" xmlns:upnp="{upnp_ns}">"#,
                r#"{entries}</DIDL-Lite>"#
            ),
            didl_ns = "urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/",
            dc_ns = "http://purl.org/dc/elements/1.1/",
            upnp_ns = "urn:schemas-upnp-org:metadata-1-0/upnp/",
            entries = entries,
        );
        format!(
            concat!(
                r#"<?xml version="1.0"?><s:Envelope xmlns:s="{soap_ns}"><s:Body>"#,
                r#"<u:BrowseResponse xmlns:u="urn:schemas-upnp-org:service:ContentDirectory:1">"#,
                r#"<Result>{result}</Result><NumberReturned>{number}</NumberReturned>"#,
                r#"<TotalMatches>{total}</TotalMatches><UpdateID>{update}</UpdateID>"#,
                r#"</u:BrowseResponse></s:Body></s:Envelope>"#
            ),
            soap_ns = "http://schemas.xmlsoap.org/soap/envelope/",
            result = escape_xml(&didl),
            number = number,
            total = total,
            update = update,
        )
    }

    fn soap_response(body: String) -> SoapResponse {
        SoapResponse {
            status: 200,
            headers: vec![("content-type".into(), "text/xml; charset=utf-8".into())],
            body: body.into_bytes(),
        }
    }

    /// Pause a fake inside its one network call so tests can issue a second
    /// command or cancel before the worker resumes.
    struct Gate {
        started: mpsc::Sender<()>,
        release: Mutex<mpsc::Receiver<()>>,
        open: AtomicBool,
    }

    fn gate() -> (Gate, mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (started, started_rx) = mpsc::channel();
        let (release_tx, release) = mpsc::channel();
        (
            Gate {
                started,
                release: Mutex::new(release),
                open: AtomicBool::new(false),
            },
            started_rx,
            release_tx,
        )
    }

    impl Gate {
        fn wait(&self) {
            let _ = self.started.send(());
            if self.open.load(Ordering::SeqCst) {
                return;
            }
            if let Ok(release) = self.release.lock() {
                let _ = release.recv_timeout(Duration::from_secs(5));
                self.open.store(true, Ordering::SeqCst);
            }
        }
    }

    struct FakeDiscovery {
        results: Mutex<VecDeque<Result<Vec<DiscoveredDevice>, String>>>,
        gate: Option<Gate>,
        calls: Arc<AtomicUsize>,
    }

    impl FakeDiscovery {
        fn new(results: Vec<Result<Vec<DiscoveredDevice>, String>>) -> Self {
            Self {
                results: Mutex::new(results.into()),
                gate: None,
                calls: Arc::new(AtomicUsize::new(0)),
            }
        }

        fn gated(mut self, gate: Gate) -> Self {
            self.gate = Some(gate);
            self
        }
    }

    impl DeviceDiscovery for FakeDiscovery {
        fn discover(&self, _target: SearchTarget) -> Result<Vec<DiscoveredDevice>, UpnpError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(gate) = &self.gate {
                gate.wait();
            }
            match self.results.lock().unwrap().pop_front() {
                Some(Ok(devices)) => Ok(devices),
                Some(Err(message)) => Err(UpnpError {
                    kind: UpnpErrorKind::Socket,
                    message,
                }),
                None => Ok(Vec::new()),
            }
        }
    }

    struct FakeFetch {
        failures: usize,
        gate: Option<Gate>,
        calls: Arc<AtomicUsize>,
    }

    impl FakeFetch {
        fn ok() -> Self {
            Self {
                failures: 0,
                gate: None,
                calls: Arc::new(AtomicUsize::new(0)),
            }
        }

        fn failing(failures: usize) -> Self {
            Self {
                failures,
                gate: None,
                calls: Arc::new(AtomicUsize::new(0)),
            }
        }

        fn gated(mut self, gate: Gate) -> Self {
            self.gate = Some(gate);
            self
        }
    }

    impl DescriptionTransport for FakeFetch {
        fn get(
            &self,
            _request: &DescriptionRequest<'_>,
            _deadline: Instant,
        ) -> Result<DescriptionResponse, FetchError> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(gate) = &self.gate {
                gate.wait();
            }
            if call < self.failures {
                return Err(FetchError {
                    kind: FetchErrorKind::Transport,
                    message: "could not fetch the UPnP device description",
                });
            }
            Ok(description_response())
        }
    }

    struct FakeBrowse {
        responses: Mutex<VecDeque<Result<SoapResponse, BrowseError>>>,
        requests: Arc<Mutex<Vec<SoapRequest>>>,
        gate: Option<Gate>,
    }

    impl FakeBrowse {
        fn new(responses: Vec<Result<SoapResponse, BrowseError>>) -> Self {
            Self {
                responses: Mutex::new(responses.into()),
                requests: Arc::new(Mutex::new(Vec::new())),
                gate: None,
            }
        }

        fn gated(mut self, gate: Gate) -> Self {
            self.gate = Some(gate);
            self
        }
    }

    impl ContentDirectoryTransport for FakeBrowse {
        fn post(
            &self,
            request: &SoapRequest,
            _deadline: Instant,
        ) -> Result<SoapResponse, BrowseError> {
            self.requests.lock().unwrap().push(request.clone());
            if let Some(gate) = &self.gate {
                gate.wait();
            }
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Ok(soap_response(soap_page(&[], 0, 0, 0))))
        }
    }

    fn fast_options() -> Options {
        Options {
            max_retries: 0,
            backoff: Duration::ZERO,
            backoff_cap: Duration::ZERO,
            ..Options::default()
        }
    }

    fn with_fetch(fetch: FakeFetch, browse: FakeBrowse, options: Options) -> UpnpService {
        UpnpService::with_options(
            Arc::new(FakeDiscovery::new(Vec::new())),
            Arc::new(fetch),
            Arc::new(browse),
            options,
        )
    }

    fn collect_until(
        service: &UpnpService,
        predicate: impl Fn(&[UpnpServiceEvent]) -> bool,
    ) -> Vec<UpnpServiceEvent> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut all = Vec::new();
        loop {
            while let Ok(event) = service.try_recv() {
                all.push(event);
            }
            if predicate(&all) {
                return all;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for event; got {all:#?}"
            );
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn token_of(event: &UpnpServiceEvent) -> RequestId {
        match event {
            UpnpServiceEvent::Devices { token, .. }
            | UpnpServiceEvent::DescriptionReady { token, .. }
            | UpnpServiceEvent::Entries { token, .. }
            | UpnpServiceEvent::Failed { token, .. }
            | UpnpServiceEvent::Progress { token, .. } => *token,
        }
    }

    #[test]
    fn discovery_results_are_deduped_across_scans_and_bounded() {
        let devices: Vec<_> = (0..MAX_DEVICES + 5)
            .map(|index| {
                device(
                    &format!("uuid:{index}"),
                    &format!("http://192.0.2.{}:{index}/desc.xml", index + 1),
                )
            })
            .collect();
        let mut first = devices.clone();
        first.push(devices[0].clone());
        let discovery = Arc::new(FakeDiscovery::new(vec![Ok(first), Ok(devices.clone())]));
        let service = UpnpService::with_options(
            discovery,
            Arc::new(FakeFetch::ok()),
            Arc::new(FakeBrowse::new(Vec::new())),
            fast_options(),
        );

        service
            .discover(RequestId::new(1), SearchTarget::MediaServer)
            .unwrap();
        let events = collect_until(&service, |events| {
            events.iter().any(|event| {
                matches!(event, UpnpServiceEvent::Devices { token, .. } if *token == RequestId::new(1))
            })
        });
        let UpnpServiceEvent::Devices { devices: found, .. } = events
            .iter()
            .find(|event| matches!(event, UpnpServiceEvent::Devices { .. }))
            .unwrap()
        else {
            unreachable!()
        };
        assert_eq!(found.len(), MAX_DEVICES);
        let unique: HashSet<&str> = found.iter().map(|device| device.usn.as_str()).collect();
        assert_eq!(unique.len(), MAX_DEVICES);

        // A refresh re-emits the same bounded, deduplicated snapshot.
        service
            .discover(RequestId::new(2), SearchTarget::MediaServer)
            .unwrap();
        let events = collect_until(&service, |events| {
            events.iter().any(|event| {
                matches!(event, UpnpServiceEvent::Devices { token, .. } if *token == RequestId::new(2))
            })
        });
        let UpnpServiceEvent::Devices { devices: found, .. } = events
            .iter()
            .rev()
            .find(|event| matches!(event, UpnpServiceEvent::Devices { .. }))
            .unwrap()
        else {
            unreachable!()
        };
        assert_eq!(found.len(), MAX_DEVICES);
    }

    #[test]
    fn description_fetch_publishes_description_and_browse_service() {
        let fetch = FakeFetch::ok();
        let calls = fetch.calls.clone();
        let service = with_fetch(fetch, FakeBrowse::new(Vec::new()), fast_options());

        service
            .fetch_description(RequestId::new(7), device("uuid:abc", LOCATION))
            .unwrap();
        let events = collect_until(&service, |events| {
            events.iter().any(|event| {
                matches!(event, UpnpServiceEvent::DescriptionReady { token, .. } if *token == RequestId::new(7))
            })
        });
        let ready = events
            .iter()
            .find_map(|event| match event {
                UpnpServiceEvent::DescriptionReady {
                    description,
                    service,
                    ..
                } => Some((description, service)),
                _ => None,
            })
            .unwrap();
        assert_eq!(ready.0.friendly_name, "Living Room");
        assert_eq!(ready.0.udn, "uuid:abc");
        assert_eq!(ready.1.control_url, "http://192.0.2.10:80/upnp/control/cd");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(events.iter().any(|event| {
            matches!(event, UpnpServiceEvent::Progress { token, stage: ProgressStage::FetchingDescription } if *token == RequestId::new(7))
        }));
        assert!(events.iter().any(|event| {
            matches!(event, UpnpServiceEvent::Progress { token, stage: ProgressStage::Done } if *token == RequestId::new(7))
        }));
    }

    #[test]
    fn description_failure_reports_failure_and_retries_only_transients() {
        let fetch = FakeFetch::failing(2);
        let calls = fetch.calls.clone();
        let service = with_fetch(
            fetch,
            FakeBrowse::new(Vec::new()),
            Options {
                max_retries: 3,
                ..fast_options()
            },
        );
        service
            .fetch_description(RequestId::new(8), device("uuid:abc", LOCATION))
            .unwrap();
        let events = collect_until(&service, |events| {
            events.iter().any(|event| {
                matches!(event, UpnpServiceEvent::DescriptionReady { token, .. } if *token == RequestId::new(8))
            })
        });
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(
            events
                .iter()
                .filter(|event| {
                    matches!(event, UpnpServiceEvent::Progress { token, stage: ProgressStage::Retrying { .. } } if *token == RequestId::new(8))
                })
                .count(),
            2
        );

        let fetch = FakeFetch::failing(usize::MAX);
        let calls = fetch.calls.clone();
        let service = with_fetch(fetch, FakeBrowse::new(Vec::new()), fast_options());
        service
            .fetch_description(RequestId::new(9), device("uuid:abc", LOCATION))
            .unwrap();
        let events = collect_until(&service, |events| {
            events.iter().any(|event| {
                matches!(event, UpnpServiceEvent::Failed { token, .. } if *token == RequestId::new(9))
            })
        });
        let failure = events.iter().find_map(|event| match event {
            UpnpServiceEvent::Failed { failure, .. } => Some(failure),
            _ => None,
        });
        let failure = failure.unwrap();
        assert_eq!(failure.kind, FailureKind::Description);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!events.iter().any(|event| {
            matches!(event, UpnpServiceEvent::DescriptionReady { .. } | UpnpServiceEvent::Entries { .. } if token_of(event) == RequestId::new(9))
        }));
    }

    #[test]
    fn browse_pages_respect_the_requested_start_offset() {
        let browse = FakeBrowse::new(vec![
            Ok(soap_response(soap_page(&["a", "b"], 2, 3, 1))),
            Ok(soap_response(soap_page(&["c"], 1, 3, 1))),
        ]);
        let requests = browse.requests.clone();
        let service = with_fetch(FakeFetch::ok(), browse, fast_options());
        service
            .fetch_description(RequestId::new(10), device("uuid:abc", LOCATION))
            .unwrap();
        collect_until(&service, |events| {
            events.iter().any(|event| {
                matches!(event, UpnpServiceEvent::DescriptionReady { token, .. } if *token == RequestId::new(10))
            })
        });

        service.browse(RequestId::new(11), "0".into(), 0).unwrap();
        let mut events = collect_until(&service, |events| {
            events.iter().any(|event| {
                matches!(event, UpnpServiceEvent::Entries { token, .. } if *token == RequestId::new(11))
            })
        });
        service.browse(RequestId::new(12), "0".into(), 2).unwrap();
        events.extend(collect_until(&service, |events| {
            events.iter().any(|event| {
                matches!(event, UpnpServiceEvent::Entries { token, .. } if *token == RequestId::new(12))
            })
        }));
        let first = events.iter().find_map(|event| match event {
            UpnpServiceEvent::Entries { token, page, .. } if *token == RequestId::new(11) => {
                Some(page)
            }
            _ => None,
        });
        let second = events.iter().find_map(|event| match event {
            UpnpServiceEvent::Entries { token, page, .. } if *token == RequestId::new(12) => {
                Some(page)
            }
            _ => None,
        });
        assert_eq!(
            first
                .unwrap()
                .entries
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(
            second
                .unwrap()
                .entries
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            ["c"]
        );
        let seen = requests.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen[0].body.contains("<StartingIndex>0</StartingIndex>"));
        assert!(seen[1].body.contains("<StartingIndex>2</StartingIndex>"));
        assert!(seen[0].url.contains("http://192.0.2.10:80/upnp/control/cd"));
    }

    #[test]
    fn browse_without_a_description_fails_before_any_request() {
        let browse = FakeBrowse::new(Vec::new());
        let requests = browse.requests.clone();
        let service = with_fetch(FakeFetch::ok(), browse, fast_options());
        service.browse(RequestId::new(13), "0".into(), 0).unwrap();
        let events = collect_until(&service, |events| {
            events.iter().any(|event| {
                matches!(event, UpnpServiceEvent::Failed { token, .. } if *token == RequestId::new(13))
            })
        });
        assert!(events.iter().any(|event| {
            matches!(event, UpnpServiceEvent::Failed { token, failure, .. }
                if *token == RequestId::new(13) && failure.kind == FailureKind::NoDevice)
        }));
        assert!(requests.lock().unwrap().is_empty());
    }

    #[test]
    fn a_newer_command_makes_the_in_flight_result_stale() {
        let (gate, started, release) = gate();
        let discovery =
            Arc::new(FakeDiscovery::new(vec![Ok(vec![device("uuid:old", LOCATION)])]).gated(gate));
        let service = UpnpService::with_options(
            discovery,
            Arc::new(FakeFetch::ok()),
            Arc::new(FakeBrowse::new(Vec::new())),
            fast_options(),
        );
        service
            .discover(RequestId::new(1), SearchTarget::All)
            .unwrap();
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        service
            .discover(RequestId::new(2), SearchTarget::All)
            .unwrap();
        release.send(()).unwrap();

        let events = collect_until(&service, |events| {
            events.iter().any(|event| {
                matches!(event, UpnpServiceEvent::Devices { token, .. } if *token == RequestId::new(2))
            })
        });
        assert!(!events.iter().any(|event| {
            token_of(event) == RequestId::new(1)
                && matches!(
                    event,
                    UpnpServiceEvent::Devices { .. } | UpnpServiceEvent::Failed { .. }
                )
        }));
    }

    #[test]
    fn cancel_discards_an_in_flight_description() {
        let (gate, started, release) = gate();
        let fetch = FakeFetch::ok().gated(gate);
        let service = with_fetch(fetch, FakeBrowse::new(Vec::new()), fast_options());
        service
            .fetch_description(RequestId::new(5), device("uuid:abc", LOCATION))
            .unwrap();
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        service.cancel(RequestId::new(5));
        release.send(()).unwrap();

        // A later command proves the worker has moved past the cancelled one.
        service
            .discover(RequestId::new(6), SearchTarget::All)
            .unwrap();
        let events = collect_until(&service, |events| {
            events.iter().any(|event| {
                matches!(event, UpnpServiceEvent::Devices { token, .. } if *token == RequestId::new(6))
            })
        });
        assert!(!events.iter().any(|event| {
            token_of(event) == RequestId::new(5)
                && matches!(
                    event,
                    UpnpServiceEvent::DescriptionReady { .. } | UpnpServiceEvent::Failed { .. }
                )
        }));
    }

    #[test]
    fn cancel_discards_an_in_flight_browse() {
        let (gate, started, release) = gate();
        let browse = FakeBrowse::new(Vec::new()).gated(gate);
        let requests = browse.requests.clone();
        let service = with_fetch(FakeFetch::ok(), browse, fast_options());
        service
            .fetch_description(RequestId::new(20), device("uuid:abc", LOCATION))
            .unwrap();
        collect_until(&service, |events| {
            events.iter().any(|event| {
                matches!(event, UpnpServiceEvent::DescriptionReady { token, .. } if *token == RequestId::new(20))
            })
        });

        service.browse(RequestId::new(21), "0".into(), 0).unwrap();
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        service.cancel(RequestId::new(21));
        release.send(()).unwrap();
        service
            .discover(RequestId::new(22), SearchTarget::All)
            .unwrap();
        let events = collect_until(&service, |events| {
            events.iter().any(|event| {
                matches!(event, UpnpServiceEvent::Devices { token, .. } if *token == RequestId::new(22))
            })
        });
        assert!(!events.iter().any(|event| {
            token_of(event) == RequestId::new(21)
                && matches!(
                    event,
                    UpnpServiceEvent::Entries { .. } | UpnpServiceEvent::Failed { .. }
                )
        }));
        assert_eq!(requests.lock().unwrap().len(), 1);
    }

    #[test]
    fn command_queue_is_bounded_and_shutdown_stops_submission() {
        let (gate, started, release) = gate();
        let discovery = Arc::new(FakeDiscovery::new(Vec::new()).gated(gate));
        let mut service = UpnpService::with_options(
            discovery,
            Arc::new(FakeFetch::ok()),
            Arc::new(FakeBrowse::new(Vec::new())),
            fast_options(),
        );
        service
            .discover(RequestId::new(1), SearchTarget::All)
            .unwrap();
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        for index in 0..COMMAND_CAPACITY {
            service
                .discover(RequestId::new(100 + index as u64), SearchTarget::All)
                .unwrap();
        }
        assert_eq!(
            service.discover(RequestId::new(999), SearchTarget::All),
            Err(SubmitError::QueueFull)
        );
        release.send(()).unwrap();
        service.shutdown();
        assert_eq!(
            service.discover(RequestId::new(1000), SearchTarget::All),
            Err(SubmitError::Shutdown)
        );
        service.shutdown();
    }
}

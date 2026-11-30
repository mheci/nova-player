//! Windows adapter that feeds real connectivity observations to the
//! UI-free [`NetworkMonitor`](crate::network_monitor::NetworkMonitor).
//!
//! `NotifyIpInterfaceChange` delivers interface notifications on a system
//! thread; each notification (plus the initial ones) samples WinRT's
//! `NetworkInformation` for online/offline/metered and pushes a small,
//! address-free observation into a bounded channel. [`poll`](Self::poll)
//! drains that channel with the caller's injected clock, so no timestamp or
//! policy decision is made on the OS thread.
//!
//! shortcut: the sender is leaked once per source so a callback already in
//! flight cannot outlive it after unregistration; upgrade to an `Arc` if
//! sources are created and dropped repeatedly.

use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::time::Instant;

use windows::Networking::Connectivity::{
    NetworkConnectivityLevel, NetworkCostType, NetworkInformation,
};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::NetworkManagement::IpHelper::{
    CancelMibChangeNotify2, MibAddInstance, MibDeleteInstance, MibInitialNotification,
    MibParameterNotification, NotifyIpInterfaceChange, MIB_IPINTERFACE_ROW, MIB_NOTIFICATION_TYPE,
};
use windows::Win32::Networking::WinSock::AF_UNSPEC;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

use crate::network_monitor::{
    Connectivity, ConnectivitySource, InterfaceChange, InterfaceChangeKind, NetworkEvent,
};

/// Upper bound on undrained observations. Callbacks never block.
pub const MAX_PENDING: usize = 64;

/// One address-free observation produced by a Win32 callback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Observation {
    state: Connectivity,
    interface: Option<(u64, InterfaceChangeKind)>,
}

impl Observation {
    /// Translate an observation into a monitor event using the caller's clock.
    fn into_event(self, now: Instant) -> NetworkEvent {
        match self.interface {
            Some((id, kind)) => NetworkEvent::Interface {
                change: InterfaceChange {
                    id,
                    kind,
                    metered: self.state.is_metered(),
                },
                state: self.state,
                at: now,
            },
            None => NetworkEvent::Connectivity {
                state: self.state,
                at: now,
            },
        }
    }
}

/// WinRT connectivity level + cost to monitor connectivity.
fn map_connectivity(level: NetworkConnectivityLevel, cost: NetworkCostType) -> Connectivity {
    if level == NetworkConnectivityLevel::None {
        Connectivity::Offline
    } else if is_metered(cost) {
        Connectivity::Metered
    } else {
        Connectivity::Online
    }
}

fn is_metered(cost: NetworkCostType) -> bool {
    matches!(cost, NetworkCostType::Fixed | NetworkCostType::Variable)
}

/// An initial notification reports an interface that already exists, so it is
/// an update rather than a fresh add.
fn map_notification(kind: MIB_NOTIFICATION_TYPE) -> Option<InterfaceChangeKind> {
    if kind == MibAddInstance {
        Some(InterfaceChangeKind::Added)
    } else if kind == MibDeleteInstance {
        Some(InterfaceChangeKind::Removed)
    } else if kind == MibInitialNotification || kind == MibParameterNotification {
        Some(InterfaceChangeKind::Updated)
    } else {
        None
    }
}

/// Non-blocking enqueue; a full queue drops the newest observation.
fn submit(tx: &SyncSender<Observation>, observation: Observation) -> bool {
    // shortcut: bounded by dropping new observations, upgrade to drop-oldest if startup freshness matters.
    tx.try_send(observation).is_ok()
}

/// RAII wrapper around the iphlpapi registration.
struct Registration(HANDLE);

impl Drop for Registration {
    fn drop(&mut self) {
        unsafe {
            let _ = CancelMibChangeNotify2(self.0);
        }
    }
}

/// Minimal RAII COM apartment for WinRT calls made on a callback thread.
struct ComApartment {
    owns: bool,
}

impl ComApartment {
    fn init() -> Self {
        let code = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self {
            owns: code == windows::Win32::Foundation::S_OK,
        }
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        if self.owns {
            unsafe { CoUninitialize() };
        }
    }
}

/// Fail-open connectivity query: any COM/WinRT failure becomes `Unknown`,
/// which neither pauses nor resumes playback.
fn observe_connectivity() -> Connectivity {
    let _apartment = ComApartment::init();
    match NetworkInformation::GetInternetConnectionProfile() {
        Ok(profile) => match (
            profile.GetNetworkConnectivityLevel(),
            profile.GetConnectionCost(),
        ) {
            (Ok(level), Ok(cost)) => match cost.NetworkCostType() {
                Ok(cost_type) => map_connectivity(level, cost_type),
                Err(_) => Connectivity::Unknown,
            },
            _ => Connectivity::Unknown,
        },
        Err(_) => Connectivity::Unknown,
    }
}

unsafe extern "system" fn on_interface_change(
    context: *const core::ffi::c_void,
    row: *const MIB_IPINTERFACE_ROW,
    notification: MIB_NOTIFICATION_TYPE,
) {
    if context.is_null() {
        return;
    }
    let tx = &*(context as *const SyncSender<Observation>);
    let state = observe_connectivity();
    let interface = if row.is_null() {
        None
    } else {
        map_notification(notification).map(|kind| ((*row).InterfaceLuid.Value, kind))
    };
    let _ = submit(tx, Observation { state, interface });
}

/// Live Win32 connectivity source. Implements [`ConnectivitySource`] by
/// draining a bounded channel of OS observations; registration failures leave
/// it inert rather than blocking playback.
pub struct Win32ConnectivitySource {
    rx: Receiver<Observation>,
    registration: Option<Registration>,
}

impl Default for Win32ConnectivitySource {
    fn default() -> Self {
        Self::new()
    }
}

impl Win32ConnectivitySource {
    /// Register with iphlpapi. On failure the source emits no events (the
    /// monitor keeps whatever initial state its caller gave it).
    pub fn new() -> Self {
        let (tx, rx) = sync_channel(MAX_PENDING);
        let leaked: &'static SyncSender<Observation> = Box::leak(Box::new(tx));
        let mut handle = HANDLE::default();
        let status = unsafe {
            NotifyIpInterfaceChange(
                AF_UNSPEC,
                Some(on_interface_change),
                Some(leaked as *const SyncSender<Observation> as *const core::ffi::c_void),
                true,
                &mut handle,
            )
        };
        let registration = if status.0 == 0 {
            Some(Registration(handle))
        } else {
            None
        };
        Self { rx, registration }
    }

    /// Whether the OS registration succeeded.
    pub fn is_registered(&self) -> bool {
        self.registration.is_some()
    }
}

impl ConnectivitySource for Win32ConnectivitySource {
    fn poll(&mut self, now: Instant) -> Vec<NetworkEvent> {
        self.rx
            .try_iter()
            .map(|observation| observation.into_event(now))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connectivity_mapping_covers_offline_metered_and_online() {
        use NetworkConnectivityLevel as Level;
        use NetworkCostType as Cost;
        assert_eq!(
            map_connectivity(Level::None, Cost::Unrestricted),
            Connectivity::Offline
        );
        assert_eq!(
            map_connectivity(Level::LocalAccess, Cost::Unrestricted),
            Connectivity::Online
        );
        assert_eq!(
            map_connectivity(Level::InternetAccess, Cost::Unrestricted),
            Connectivity::Online
        );
        assert_eq!(
            map_connectivity(Level::InternetAccess, Cost::Fixed),
            Connectivity::Metered
        );
        assert_eq!(
            map_connectivity(Level::LocalAccess, Cost::Variable),
            Connectivity::Metered
        );
        assert_eq!(
            map_connectivity(Level::InternetAccess, Cost::Unknown),
            Connectivity::Online
        );
        assert_eq!(
            map_connectivity(Level::None, Cost::Fixed),
            Connectivity::Offline
        );
        assert!(!is_metered(Cost::Unknown));
        assert!(!is_metered(Cost::Unrestricted));
        assert!(is_metered(Cost::Fixed));
        assert!(is_metered(Cost::Variable));
    }

    #[test]
    fn notification_mapping_distinguishes_add_remove_update_and_unknown() {
        assert_eq!(
            map_notification(MibAddInstance),
            Some(InterfaceChangeKind::Added)
        );
        assert_eq!(
            map_notification(MibDeleteInstance),
            Some(InterfaceChangeKind::Removed)
        );
        assert_eq!(
            map_notification(MibInitialNotification),
            Some(InterfaceChangeKind::Updated)
        );
        assert_eq!(
            map_notification(MibParameterNotification),
            Some(InterfaceChangeKind::Updated)
        );
        assert_eq!(map_notification(MIB_NOTIFICATION_TYPE(99)), None);
    }

    #[test]
    fn observations_become_timestamped_events_with_metered_flag() {
        let now = Instant::now();
        let connectivity = Observation {
            state: Connectivity::Online,
            interface: None,
        }
        .into_event(now);
        assert_eq!(
            connectivity,
            NetworkEvent::Connectivity {
                state: Connectivity::Online,
                at: now,
            }
        );

        let interface = Observation {
            state: Connectivity::Metered,
            interface: Some((42, InterfaceChangeKind::Added)),
        }
        .into_event(now);
        assert_eq!(
            interface,
            NetworkEvent::Interface {
                change: InterfaceChange {
                    id: 42,
                    kind: InterfaceChangeKind::Added,
                    metered: true,
                },
                state: Connectivity::Metered,
                at: now,
            }
        );
    }

    #[test]
    fn observation_queue_is_bounded_and_drops_newest_when_full() {
        let (tx, rx) = sync_channel(MAX_PENDING);
        let observation = Observation {
            state: Connectivity::Offline,
            interface: None,
        };
        for _ in 0..MAX_PENDING {
            assert!(submit(&tx, observation));
        }
        assert!(!submit(&tx, observation));
        assert_eq!(rx.try_iter().count(), MAX_PENDING);
    }

    #[test]
    #[ignore = "live OS registration; needs a Windows networking stack and COM"]
    fn live_registration_registers_and_drains() {
        let mut source = Win32ConnectivitySource::new();
        assert!(source.is_registered());
        std::thread::sleep(std::time::Duration::from_millis(200));
        let _ = source.poll(Instant::now());
    }
}

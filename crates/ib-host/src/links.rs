//! Cable links: what brings a tablet on a USB cable to this host. One
//! loop in the server decides whom to reach (any paired tablet while no
//! session runs, the current tablet when its Wi-Fi session could move onto
//! the cable) and asks each link; how a link reaches a tablet is its own:
//!
//! - [`TetherLink`]: Android USB tethering; the host dials the tablet's
//!   address on the tethering network (QUIC).
//! - [`UsbmuxLink`]: an iPad through `usbmuxd`; the host dials the app's
//!   port through the mux and relays into its own TLS listener.
//! - [`AdbLink`] (Advanced): `adb reverse`, so a tablet with USB debugging
//!   dials this host over the cable itself.
//!
//! A new kind of cable connection is one more [`CableLink`].

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use ib_transport::Fingerprint;

use crate::usbmux::{MuxAddress, MuxError};

/// Whose session the host wants over a cable right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Want {
    /// No session runs: any of these paired tablets.
    Any(Vec<Fingerprint>),
    /// A session runs over the network: this tablet, to move it.
    Upgrade(Fingerprint),
    /// A session runs over a cable already.
    Nothing,
}

impl Want {
    /// The tablets wanted.
    pub fn tablets(&self) -> Vec<Fingerprint> {
        match self {
            Self::Any(all) => all.clone(),
            Self::Upgrade(one) => vec![*one],
            Self::Nothing => Vec::new(),
        }
    }
}

/// What a link may use of the host.
pub trait LinkHost: Send + Sync {
    /// The host's TLS-over-TCP listener, for links that relay into it.
    fn tcp_addr(&self) -> Option<SocketAddr>;

    /// Dials a tablet listening at `addr` (QUIC), accepting only `tablets`,
    /// and starts its session. `Ok(true)` once a session is handed over.
    fn dial<'a>(
        &'a self,
        addr: SocketAddr,
        tablets: Vec<Fingerprint>,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<bool>> + Send + 'a>>;
}

pub type LinkFuture<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

/// Something that brings tablets on a cable to this host.
pub trait CableLink: Send + Sync + std::fmt::Debug {
    fn name(&self) -> &'static str;

    /// One look at the cable (about once a second): reach the tablets the
    /// host wants there.
    fn reach<'a>(&'a self, want: &'a Want, host: &'a dyn LinkHost) -> LinkFuture<'a>;
}

/// The links every host has: tethering and `usbmuxd` need no setup.
pub fn defaults() -> Vec<Arc<dyn CableLink>> {
    vec![
        Arc::new(TetherLink::default()),
        Arc::new(UsbmuxLink::new(MuxAddress::system(), UsbmuxLink::IPAD_PORT)),
    ]
}

/// Android USB tethering: the tablet is this computer's gateway on the
/// cable's network; the host dials it there (outgoing connections need no
/// firewall rule).
#[derive(Debug, Default)]
pub struct TetherLink {
    tip_shown: AtomicBool,
}

impl CableLink for TetherLink {
    fn name(&self) -> &'static str {
        "tethering"
    }

    fn reach<'a>(&'a self, want: &'a Want, host: &'a dyn LinkHost) -> LinkFuture<'a> {
        Box::pin(async move {
            let tablets = want.tablets();
            if tablets.is_empty() {
                return;
            }
            for link in crate::usb::tether_links() {
                if !self.tip_shown.swap(true, Ordering::Relaxed) {
                    tracing::info!(
                        tablet = %link.tablet,
                        "USB tethering link found. Tip: run `inkbridge-host --fix-usb-routing` once so this PC's \
                         internet traffic doesn't go through the tablet."
                    );
                }
                let addr = SocketAddr::new(IpAddr::V4(link.tablet), ib_protocol::DEFAULT_PORT);
                match host.dial(addr, tablets.clone()).await {
                    Ok(true) => {
                        tracing::info!(%addr, "tablet reached over USB");
                        return;
                    }
                    Ok(false) => {}
                    // The tablet isn't listening (app closed) or refused us.
                    Err(e) => tracing::debug!(%addr, "USB dial failed: {e:#}"),
                }
            }
        })
    }
}

/// iPads through `usbmuxd`: the app listens on [`UsbmuxLink::IPAD_PORT`]
/// while it wants a USB session; the host opens the session's three
/// connections there and relays them into its own TLS listener.
pub struct UsbmuxLink {
    address: MuxAddress,
    port: u16,
    /// Live relays per device: dialled again once a session's are closed.
    live: Mutex<HashMap<u64, Arc<AtomicUsize>>>,
    said_unavailable: AtomicBool,
}

impl std::fmt::Debug for UsbmuxLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UsbmuxLink")
            .field("address", &self.address)
            .finish_non_exhaustive()
    }
}

impl UsbmuxLink {
    /// The port the iPad app listens on for USB sessions.
    pub const IPAD_PORT: u16 = crate::usbmux::IPAD_PORT;

    pub fn new(address: MuxAddress, port: u16) -> Self {
        Self {
            address,
            port,
            live: Mutex::new(HashMap::new()),
            said_unavailable: AtomicBool::new(false),
        }
    }
}

impl CableLink for UsbmuxLink {
    fn name(&self) -> &'static str {
        "usbmuxd"
    }

    fn reach<'a>(&'a self, want: &'a Want, host: &'a dyn LinkHost) -> LinkFuture<'a> {
        Box::pin(async move {
            // The app listens only while it wants a session; a cable
            // session already running is enough.
            if *want == Want::Nothing {
                return;
            }
            let Some(tcp) = host.tcp_addr() else { return };
            let local = SocketAddr::from(([127, 0, 0, 1], tcp.port()));
            let devices = match crate::usbmux::list_devices(&self.address).await {
                Ok(d) => d,
                Err(e) => {
                    if !self.said_unavailable.swap(true, Ordering::Relaxed) {
                        tracing::debug!("iPads over USB: {e}");
                    }
                    return;
                }
            };
            let busy: HashSet<u64> = {
                let mut live = self
                    .live
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                live.retain(|id, n| {
                    devices.iter().any(|d| d.id == *id) && n.load(Ordering::Acquire) > 0
                });
                live.keys().copied().collect()
            };
            for device in devices.into_iter().filter(|d| !busy.contains(&d.id)) {
                match crate::usbmux::dial(&self.address, &device, self.port, local).await {
                    Ok(relays) => {
                        tracing::info!(serial = %device.serial, "iPad on USB: connecting over the cable");
                        self.live
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .insert(device.id, relays);
                    }
                    // The app isn't waiting for a USB session.
                    Err(MuxError::Refused) => {}
                    Err(e) => tracing::debug!(serial = %device.serial, "iPad on USB: {e}"),
                }
            }
        })
    }
}

/// Advanced: `adb reverse` for tablets with USB debugging, so they reach
/// this host's port through the cable themselves.
#[derive(Debug)]
pub struct AdbLink {
    adb: PathBuf,
    port: u16,
    reversed: Mutex<HashSet<String>>,
}

impl AdbLink {
    pub fn new(adb: PathBuf, port: u16) -> Self {
        Self {
            adb,
            port,
            reversed: Mutex::new(HashSet::new()),
        }
    }
}

impl CableLink for AdbLink {
    fn name(&self) -> &'static str {
        "adb"
    }

    /// Sets up `adb reverse` for every new tablet, whoever the host wants:
    /// the tablet decides when to connect.
    fn reach<'a>(&'a self, _want: &'a Want, _host: &'a dyn LinkHost) -> LinkFuture<'a> {
        Box::pin(async move {
            let (adb, port) = (self.adb.clone(), self.port);
            let known: HashSet<String> = self
                .reversed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let done =
                tokio::task::spawn_blocking(move || crate::adb::reverse_new(&adb, port, &known))
                    .await;
            if let Ok(now) = done {
                *self
                    .reversed
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = now;
            }
        })
    }
}

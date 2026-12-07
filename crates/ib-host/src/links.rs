//! Cable links: what brings a tablet on a USB cable to this host. One
//! loop in the server decides whom to reach (any paired tablet while no
//! session runs; while one runs, the other tablets, in case their user asks
//! for the computer, and the current tablet when its Wi-Fi session could
//! move onto the cable) and asks each link; how a link reaches a tablet is
//! its own:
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
use std::time::{Duration, Instant};

use ib_transport::Fingerprint;

use crate::usbmux::{MuxAddress, MuxError};

/// How often a tablet is dialled while another tablet's session runs. It
/// answers busy unless its user just asked for the computer, so an idle
/// tablet on the cable isn't kept busy with handshakes.
pub const BUSY_REDIAL: Duration = Duration::from_secs(3);

/// Whose session the host wants over a cable right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Want {
    /// No session runs: any of these paired tablets.
    Any(Vec<Fingerprint>),
    /// A tablet's session runs.
    Busy {
        /// The other paired tablets: one whose user asks for the computer
        /// takes it over, the others answer busy. Dialled at most every
        /// [`BUSY_REDIAL`].
        others: Vec<Fingerprint>,
        /// The tablet in session while its session runs over the network,
        /// to move it onto the cable. Paced like the others.
        upgrade: Option<Fingerprint>,
        /// Where the session in progress comes from: the cable it runs
        /// on is not dialled.
        current: IpAddr,
    },
}

impl Want {
    /// The tablets wanted.
    pub fn tablets(&self) -> Vec<Fingerprint> {
        match self {
            Self::Any(all) => all.clone(),
            Self::Busy {
                others, upgrade, ..
            } => others.iter().chain(upgrade).copied().collect(),
        }
    }

    /// Whether a session runs (dialling is then paced, see [`Pace`]).
    pub fn busy(&self) -> bool {
        matches!(self, Self::Busy { .. })
    }
}

/// Paces dialling while a session runs: each device at most every
/// [`BUSY_REDIAL`]. While none runs, every look dials.
#[derive(Debug)]
pub struct Pace<K> {
    last: Mutex<HashMap<K, Instant>>,
}

impl<K> Default for Pace<K> {
    fn default() -> Self {
        Self {
            last: Mutex::new(HashMap::new()),
        }
    }
}

impl<K: std::hash::Hash + Eq + Copy> Pace<K> {
    /// Whether to dial `device` now; if so, remembers when.
    pub fn due(&self, device: K, busy: bool) -> bool {
        self.due_at(device, busy, Instant::now())
    }

    fn due_at(&self, device: K, busy: bool, now: Instant) -> bool {
        let mut last = self
            .last
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        last.retain(|_, at| now.saturating_duration_since(*at) < BUSY_REDIAL);
        if busy && last.contains_key(&device) {
            return false;
        }
        last.insert(device, now);
        true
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
    pace: Pace<std::net::Ipv4Addr>,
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
                let session_here = matches!(want, Want::Busy { current, .. } if *current == IpAddr::V4(link.tablet));
                if session_here || !self.pace.due(link.tablet, want.busy()) {
                    continue;
                }
                if !self.tip_shown.swap(true, Ordering::Relaxed) {
                    tracing::info!(
                        tablet = %link.tablet,
                        "USB tethering link found. Tip: run `inkbridge-host --fix-usb-routing` once so this PC's \
                         internet traffic doesn't go through the tablet."
                    );
                }
                let addr = SocketAddr::new(IpAddr::V4(link.tablet), ib_protocol::DEFAULT_PORT);
                match host.dial(addr, tablets.clone()).await {
                    // While a session runs, most tablets reached decline
                    // (busy): look at the other links too, and keep the
                    // log quiet.
                    Ok(true) if want.busy() => {
                        tracing::debug!(%addr, "tablet reached over USB");
                    }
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
    /// The session in progress keeps its device's relays live, so that
    /// device isn't dialled.
    live: Mutex<HashMap<u64, Arc<AtomicUsize>>>,
    pace: Pace<u64>,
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
            pace: Pace::default(),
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
            // The app listens only while it wants a session (waiting on
            // its home screen, or the user asked for this computer).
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
            let due = devices
                .into_iter()
                .filter(|d| !busy.contains(&d.id) && self.pace.due(d.id, want.busy()));
            for device in due {
                match crate::usbmux::dial(&self.address, &device, self.port, local).await {
                    Ok(relays) => {
                        // While a session runs, an idle iPad is reached
                        // every few seconds and declines: not news.
                        if want.busy() {
                            tracing::debug!(serial = %device.serial, "iPad on USB: connecting over the cable");
                        } else {
                            tracing::info!(serial = %device.serial, "iPad on USB: connecting over the cable");
                        }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn fingerprint() -> Fingerprint {
        ib_transport::Identity::generate().unwrap().fingerprint()
    }

    #[test]
    fn a_busy_host_wants_the_other_tablets_and_the_current_one_to_upgrade() {
        let (a, b) = (fingerprint(), fingerprint());
        let want = Want::Busy {
            others: vec![a],
            upgrade: Some(b),
            current: IpAddr::from([192, 168, 1, 20]),
        };
        assert_eq!(want.tablets(), [a, b]);
        assert!(want.busy());
        assert!(!Want::Any(vec![a]).busy());
    }

    /// While a session runs, a tablet on the cable answers busy unless its
    /// user asked: it is dialled at most every few seconds, each device on
    /// its own clock. While none runs, every look dials.
    #[test]
    fn dialling_is_paced_only_while_a_session_runs() {
        let pace = Pace::<u64>::default();
        let t0 = Instant::now();
        assert!(pace.due_at(1, false, t0));
        assert!(pace.due_at(1, false, t0), "idle: dial at every look");
        assert!(!pace.due_at(1, true, t0 + Duration::from_secs(1)));
        assert!(
            pace.due_at(2, true, t0 + Duration::from_secs(1)),
            "another device"
        );
        assert!(!pace.due_at(1, true, t0 + BUSY_REDIAL * 99 / 100));
        assert!(pace.due_at(1, true, t0 + BUSY_REDIAL));
        assert!(!pace.due_at(2, true, t0 + Duration::from_secs(2)));
    }
}

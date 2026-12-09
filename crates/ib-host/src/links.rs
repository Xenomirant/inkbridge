//! Cable links: what brings a tablet on a USB cable to this host. One
//! loop in the server decides whom to reach (any paired tablet while no
//! session runs; while sessions run, the tablets not in session, which
//! start a session beside them while the host has room and take one over
//! when their user asks, and the tablets in session whose Wi-Fi session
//! could move onto the cable) and asks each link; how a link reaches a
//! tablet is its own:
//!
//! - [`TetherLink`]: Android USB tethering; the host dials the tablet's
//!   address on the tethering network (QUIC).
//! - [`UsbmuxLink`]: an iPad through `usbmuxd`; the host dials the app's
//!   port through the mux and relays into its own TLS listener.
//! - [`AdbLink`] (Advanced): `adb reverse`, so a tablet with USB debugging
//!   dials this host over the cable itself.
//!
//! The network is one more link ([`NetworkLink`], ADR-0017): the host dials
//! a paired tablet at the addresses it reported, for when the tablet can't
//! reach the host (a firewall blocks incoming connections).
//!
//! A new kind of cable connection is one more [`CableLink`].

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ib_transport::{Fingerprint, HandshakeFailure};

use crate::usbmux::{MuxAddress, MuxError};

/// How often a tablet is dialled while another tablet's session runs. It
/// answers busy unless its user just asked for the computer, so an idle
/// tablet on the cable isn't kept busy with handshakes. A paired tablet
/// connecting over the network is a sign that its user asked: then every
/// device is dialled at once ([`CableLink::hurry`]).
pub const BUSY_REDIAL: Duration = Duration::from_secs(3);

/// Whose session the host wants over a cable right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Want {
    /// No session runs: any of these paired tablets.
    Any(Vec<Fingerprint>),
    /// Sessions run.
    Busy {
        /// The paired tablets not in session. While the host has room
        /// (several tablets at once), they start a session beside the
        /// others; when it is full, one whose user asks for the computer
        /// takes a session over and the others answer busy. Dialled at
        /// most every [`BUSY_REDIAL`].
        others: Vec<Fingerprint>,
        /// The tablets in session over the network, to move them onto the
        /// cable. Paced like the others.
        upgrade: Vec<Fingerprint>,
        /// Where the sessions in progress come from: the cables they run
        /// on are not dialled.
        sessions: Vec<IpAddr>,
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

    /// Lets every device out at the next look, busy or not.
    pub fn clear(&self) {
        self.last
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }
}

/// How a dial on a cable went, for [`CableNotes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The tablet refused this host's certificate: it waits for another
    /// computer.
    Refused,
    /// The TLS handshake failed otherwise.
    Failed(String),
    /// The handshake went through (a session ran, or the tablet declined
    /// as busy).
    Through,
}

impl Outcome {
    /// Sums up the handshakes of one dial (several connections): a
    /// refusal says the most, then any other failure.
    pub fn of(failures: impl IntoIterator<Item = Option<HandshakeFailure>>) -> Self {
        let mut outcome = Self::Through;
        for failure in failures.into_iter().flatten() {
            match failure {
                HandshakeFailure::CertificateRefused => return Self::Refused,
                HandshakeFailure::Other(why) if outcome == Self::Through => {
                    outcome = Self::Failed(why);
                }
                HandshakeFailure::Other(_) => {}
            }
        }
        outcome
    }
}

/// A tablet refusing this host is one episode while the refusals keep
/// coming at least this often: said once.
pub const REFUSALS_APART: Duration = Duration::from_secs(30);

/// Other handshake failures of one tablet are said at most this often.
pub const FAILURES_APART: Duration = Duration::from_secs(60);

/// Says at info level why tablets on a cable don't connect, without
/// saying it at every look (about once a second): that a tablet waits for
/// another computer once per episode, other handshake failures at most
/// every [`FAILURES_APART`].
#[derive(Debug)]
pub struct CableNotes<K> {
    notes: Mutex<HashMap<K, Note>>,
}

#[derive(Debug, Default)]
struct Note {
    /// The last refusal of this episode.
    refused: Option<Instant>,
    /// When another failure was said last.
    failed: Option<Instant>,
}

impl<K> Default for CableNotes<K> {
    fn default() -> Self {
        Self {
            notes: Mutex::new(HashMap::new()),
        }
    }
}

impl<K: std::hash::Hash + Eq + Copy> CableNotes<K> {
    /// Logs what `outcome` of a dial to `device` (called `name` in the
    /// line) says, if it is news.
    pub fn note(&self, device: K, name: &str, outcome: &Outcome) {
        if let Some(line) = self.line(device, name, outcome, Instant::now()) {
            tracing::info!("{line}");
        }
    }

    /// Whether dialling `device` again is news for the info log: not
    /// while a session runs (tablets decline as busy) nor while the device
    /// keeps failing (its failure is said instead, rate-limited).
    pub fn dial_is_news(&self, device: K, busy: bool) -> bool {
        !busy && !self.failing(device, Instant::now())
    }

    fn failing(&self, device: K, now: Instant) -> bool {
        let recent =
            |t: Option<Instant>, apart| t.is_some_and(|t| now.saturating_duration_since(t) < apart);
        self.notes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&device)
            .is_some_and(|n| recent(n.refused, REFUSALS_APART) || recent(n.failed, FAILURES_APART))
    }

    /// Whether `device` is in an episode of refusing this host.
    #[cfg(all(test, unix))] // its test needs a unix socket
    pub(crate) fn waiting(&self, device: K) -> bool {
        self.notes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&device)
            .is_some_and(|n| n.refused.is_some())
    }

    fn line(&self, device: K, name: &str, outcome: &Outcome, now: Instant) -> Option<String> {
        let mut notes = self
            .notes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let note = notes.entry(device).or_default();
        match outcome {
            Outcome::Refused => {
                let news = note
                    .refused
                    .is_none_or(|t| now.saturating_duration_since(t) >= REFUSALS_APART);
                note.refused = Some(now);
                news.then(|| format!("{name} on USB is waiting for another computer"))
            }
            Outcome::Failed(why) => {
                note.refused = None;
                let due = note
                    .failed
                    .is_none_or(|t| now.saturating_duration_since(t) >= FAILURES_APART);
                due.then(|| {
                    note.failed = Some(now);
                    format!("{name} on USB: the connection failed ({why})")
                })
            }
            Outcome::Through => {
                notes.remove(&device);
                None
            }
        }
    }
}

/// What a link may use of the host.
pub trait LinkHost: Send + Sync {
    /// The host's TLS-over-TCP listener, for links that relay into it.
    fn tcp_addr(&self) -> Option<SocketAddr>;

    /// Why a connection relayed into [`tcp_addr`](Self::tcp_addr) from
    /// `from` failed its handshake, if it did (asked once).
    fn tcp_handshake_failure(&self, from: SocketAddr) -> Option<HandshakeFailure>;

    /// Where paired tablet `tablet` last said it listens on the network
    /// (empty while the store is busy: the next look asks again).
    fn addresses(&self, tablet: Fingerprint) -> Vec<SocketAddr>;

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

    /// A paired tablet just connected over the network: at the next look,
    /// dial every device on this link, also those the pace would hold back
    /// ([`Pace::clear`]). The tablet holds that connection unused for a
    /// moment when it may be on a cable, and takes the cable if this host
    /// dials it there by then. A link can't tell which device the tablet
    /// is, so it dials them all, once.
    fn hurry(&self) {}
}

/// The links every host has: tethering, `usbmuxd` and the network need no
/// setup.
pub fn defaults() -> Vec<Arc<dyn CableLink>> {
    vec![
        Arc::new(TetherLink::default()),
        Arc::new(UsbmuxLink::new(MuxAddress::system(), UsbmuxLink::IPAD_PORT)),
        Arc::new(NetworkLink::default()),
    ]
}

/// The network (ADR-0017): dials the paired tablets not in session at the
/// addresses they reported. A tablet listens there only while its app
/// connects (a tap, a scanned code, a reconnect), so most dials go
/// unanswered: each address is dialled at most every [`BUSY_REDIAL`], all
/// at once, whether or not sessions run. The tablet's own connection and
/// this one race; the tablet keeps the first.
#[derive(Debug, Default)]
pub struct NetworkLink {
    pace: Pace<SocketAddr>,
}

impl NetworkLink {
    /// The tablets to dial: not those in session (an `upgrade` is for the
    /// cable).
    fn wanted(want: &Want) -> &[Fingerprint] {
        match want {
            Want::Any(all) => all,
            Want::Busy { others, .. } => others,
        }
    }
}

impl CableLink for NetworkLink {
    fn name(&self) -> &'static str {
        "network"
    }

    fn reach<'a>(&'a self, want: &'a Want, host: &'a dyn LinkHost) -> LinkFuture<'a> {
        Box::pin(async move {
            let mut dials = Vec::new();
            for &tablet in Self::wanted(want) {
                for addr in host.addresses(tablet) {
                    if self.pace.due(addr, true) {
                        dials.push(async move { (addr, host.dial(addr, vec![tablet]).await) });
                    }
                }
            }
            for (addr, dialled) in futures_util::future::join_all(dials).await {
                match dialled {
                    Ok(true) => tracing::info!(%addr, "reached a tablet on the network"),
                    Ok(false) => {}
                    // Unanswered is the usual case: the app isn't connecting.
                    Err(e) => tracing::trace!(%addr, "no tablet on the network: {e:#}"),
                }
            }
        })
    }
}

/// Android USB tethering: the tablet is this computer's gateway on the
/// cable's network; the host dials it there (outgoing connections need no
/// firewall rule).
#[derive(Debug, Default)]
pub struct TetherLink {
    tip_shown: AtomicBool,
    pace: Pace<std::net::Ipv4Addr>,
    notes: CableNotes<std::net::Ipv4Addr>,
}

impl CableLink for TetherLink {
    fn name(&self) -> &'static str {
        "tethering"
    }

    fn hurry(&self) {
        self.pace.clear();
    }

    fn reach<'a>(&'a self, want: &'a Want, host: &'a dyn LinkHost) -> LinkFuture<'a> {
        Box::pin(async move {
            let tablets = want.tablets();
            if tablets.is_empty() {
                return;
            }
            for link in crate::usb::tether_links() {
                let session_here = matches!(want, Want::Busy { sessions, .. } if sessions.contains(&IpAddr::V4(link.tablet)));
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
                let name = format!("The tablet at {}", link.tablet);
                let dialled = host.dial(addr, tablets.clone()).await;
                match &dialled {
                    Ok(_) => self.notes.note(link.tablet, &name, &Outcome::Through),
                    Err(e) => {
                        let failure = e
                            .downcast_ref::<ib_transport::TransportError>()
                            .and_then(ib_transport::TransportError::handshake_failure);
                        if failure.is_some() {
                            self.notes.note(link.tablet, &name, &Outcome::of([failure]));
                        }
                    }
                }
                match dialled {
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
    live: Mutex<HashMap<u64, Dialled>>,
    pace: Pace<u64>,
    said_unavailable: AtomicBool,
    notes: CableNotes<u64>,
}

/// The relays of a dial to an iPad.
#[derive(Debug)]
struct Dialled {
    relays: crate::usbmux::Relays,
    serial: String,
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

    /// Whether the iPad with usbmuxd's id `device` refuses this host.
    #[cfg(all(test, unix))] // its test needs a unix socket
    pub(crate) fn waiting(&self, device: u64) -> bool {
        self.notes.waiting(device)
    }

    pub fn new(address: MuxAddress, port: u16) -> Self {
        Self {
            address,
            port,
            live: Mutex::new(HashMap::new()),
            pace: Pace::default(),
            said_unavailable: AtomicBool::new(false),
            notes: CableNotes::default(),
        }
    }
}

impl CableLink for UsbmuxLink {
    fn name(&self) -> &'static str {
        "usbmuxd"
    }

    fn hurry(&self) {
        self.pace.clear();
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
            let (busy, ended): (HashSet<u64>, Vec<(u64, Dialled)>) = {
                let mut live = self
                    .live
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let ids: Vec<u64> = live.keys().copied().collect();
                let mut ended = Vec::new();
                for id in ids {
                    let open = devices.iter().any(|d| d.id == id)
                        && live[&id].relays.live.load(Ordering::Acquire) > 0;
                    if !open && let Some(dialled) = live.remove(&id) {
                        ended.push((id, dialled));
                    }
                }
                (live.keys().copied().collect(), ended)
            };
            // Relays that closed: the host says whether the iPad refused it.
            for (id, dialled) in ended {
                let failures = dialled
                    .relays
                    .from
                    .iter()
                    .map(|&from| host.tcp_handshake_failure(from));
                let outcome = Outcome::of(failures.collect::<Vec<_>>());
                self.notes
                    .note(id, &format!("The iPad {}", dialled.serial), &outcome);
            }
            let due = devices
                .into_iter()
                .filter(|d| !busy.contains(&d.id) && self.pace.due(d.id, want.busy()));
            for device in due {
                match crate::usbmux::dial(&self.address, &device, self.port, local).await {
                    Ok(relays) => {
                        // While a session runs, an idle iPad is reached
                        // every few seconds and declines, and one that
                        // refuses this host is dialled at every look: not
                        // news.
                        if self.notes.dial_is_news(device.id, want.busy()) {
                            tracing::info!(serial = %device.serial, "iPad on USB: connecting over the cable");
                        } else {
                            tracing::debug!(serial = %device.serial, "iPad on USB: connecting over the cable");
                        }
                        self.live
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .insert(
                                device.id,
                                Dialled {
                                    relays,
                                    serial: device.serial.clone(),
                                },
                            );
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

    /// A host whose tablets report addresses and whose dials are recorded.
    #[derive(Default)]
    struct Dials {
        addresses: HashMap<Fingerprint, Vec<SocketAddr>>,
        dialled: Mutex<Vec<(SocketAddr, Vec<Fingerprint>)>>,
    }

    impl LinkHost for Dials {
        fn tcp_addr(&self) -> Option<SocketAddr> {
            None
        }

        fn tcp_handshake_failure(&self, _from: SocketAddr) -> Option<HandshakeFailure> {
            None
        }

        fn addresses(&self, tablet: Fingerprint) -> Vec<SocketAddr> {
            self.addresses.get(&tablet).cloned().unwrap_or_default()
        }

        fn dial<'a>(
            &'a self,
            addr: SocketAddr,
            tablets: Vec<Fingerprint>,
        ) -> Pin<Box<dyn Future<Output = anyhow::Result<bool>> + Send + 'a>> {
            self.dialled.lock().unwrap().push((addr, tablets));
            Box::pin(async { anyhow::bail!("unanswered") })
        }
    }

    #[tokio::test]
    async fn the_network_link_dials_each_tablet_at_its_addresses_paced() {
        let (a, b) = (Fingerprint([1; 32]), Fingerprint([2; 32]));
        let at = |s: &str| -> SocketAddr { s.parse().unwrap() };
        let host = Dials {
            addresses: HashMap::from([
                (a, vec![at("10.0.0.1:27841"), at("[2001:db8::1]:27841")]),
                (b, vec![at("10.0.0.2:27841")]),
            ]),
            ..Dials::default()
        };
        let link = NetworkLink::default();
        link.reach(&Want::Any(vec![a, b]), &host).await;
        let mut dialled = host.dialled.lock().unwrap().clone();
        dialled.sort_by_key(|(addr, _)| *addr);
        assert_eq!(
            dialled,
            [
                (at("10.0.0.1:27841"), vec![a]),
                (at("10.0.0.2:27841"), vec![b]),
                (at("[2001:db8::1]:27841"), vec![a]),
            ]
        );
        // Unanswered addresses wait for BUSY_REDIAL before the next dial.
        link.reach(&Want::Any(vec![a, b]), &host).await;
        assert_eq!(host.dialled.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn the_network_link_leaves_tablets_in_session_alone() {
        let (a, b) = (Fingerprint([1; 32]), Fingerprint([2; 32]));
        let host = Dials {
            addresses: HashMap::from([
                (a, vec!["10.0.0.1:27841".parse().unwrap()]),
                (b, vec!["10.0.0.2:27841".parse().unwrap()]),
            ]),
            ..Dials::default()
        };
        let want = Want::Busy {
            others: vec![b],
            upgrade: vec![a],
            sessions: vec!["10.0.0.1".parse().unwrap()],
        };
        NetworkLink::default().reach(&want, &host).await;
        let dialled = host.dialled.lock().unwrap().clone();
        assert_eq!(dialled, [("10.0.0.2:27841".parse().unwrap(), vec![b])]);
    }

    fn fingerprint() -> Fingerprint {
        ib_transport::Identity::generate().unwrap().fingerprint()
    }

    #[test]
    fn a_busy_host_wants_the_other_tablets_and_those_in_session_to_upgrade() {
        let (a, b, c) = (fingerprint(), fingerprint(), fingerprint());
        let want = Want::Busy {
            others: vec![a],
            upgrade: vec![b, c],
            sessions: vec![
                IpAddr::from([192, 168, 1, 20]),
                IpAddr::from([192, 168, 1, 21]),
            ],
        };
        assert_eq!(want.tablets(), [a, b, c]);
        assert!(want.busy());
        assert!(!Want::Any(vec![a]).busy());
    }

    /// A tablet that waits for another computer is said once per episode,
    /// not at every look; other failures at most once a minute.
    #[test]
    fn cable_failures_are_said_once_not_every_second() {
        let notes = CableNotes::<u64>::default();
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let said = |device, outcome: &Outcome, now| notes.line(device, "The iPad X", outcome, now);
        assert_eq!(
            said(1, &Outcome::Refused, at(0)).as_deref(),
            Some("The iPad X on USB is waiting for another computer")
        );
        for s in 1..=40 {
            assert_eq!(said(1, &Outcome::Refused, at(s)), None, "second {s}");
        }
        assert!(
            said(2, &Outcome::Refused, at(40)).is_some(),
            "another device"
        );
        // A gap in the refusals ends the episode; so does a session.
        assert!(said(1, &Outcome::Refused, at(40) + REFUSALS_APART).is_some());
        assert_eq!(said(1, &Outcome::Through, at(80)), None);
        assert!(said(1, &Outcome::Refused, at(81)).is_some());

        let failed = Outcome::Failed("bad record MAC".into());
        assert_eq!(
            said(3, &failed, at(0)).as_deref(),
            Some("The iPad X on USB: the connection failed (bad record MAC)")
        );
        assert_eq!(said(3, &failed, at(30)), None);
        assert!(said(3, &failed, at(0) + FAILURES_APART).is_some());
    }

    /// An iPad that waits for another computer is dialled at every look:
    /// "connecting over the cable" is news for the first dial only, until
    /// a session goes through or the failures stop.
    #[test]
    fn dialling_a_failing_tablet_again_is_not_news() {
        let notes = CableNotes::<u64>::default();
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        assert!(!notes.failing(1, t0), "a new device");
        assert!(notes.dial_is_news(1, false));
        assert!(!notes.dial_is_news(1, true), "busy");
        notes.line(1, "X", &Outcome::Refused, at(0));
        for s in 1..=40 {
            notes.line(1, "X", &Outcome::Refused, at(s));
            assert!(notes.failing(1, at(s)), "second {s}");
        }
        assert!(!notes.failing(2, at(40)), "another device");
        assert!(
            !notes.failing(1, at(40) + REFUSALS_APART),
            "refusals stopped"
        );
        notes.line(1, "X", &Outcome::Through, at(41));
        assert!(notes.dial_is_news(1, false), "a session went through");

        notes.line(3, "X", &Outcome::Failed("eof".into()), at(0));
        assert!(notes.failing(3, at(30)));
        assert!(!notes.failing(3, at(0) + FAILURES_APART));
    }

    #[test]
    fn a_refusal_says_the_most_about_a_dial() {
        let other = || Some(HandshakeFailure::Other("eof".into()));
        assert_eq!(
            Outcome::of([other(), Some(HandshakeFailure::CertificateRefused), None]),
            Outcome::Refused
        );
        assert_eq!(Outcome::of([None, other()]), Outcome::Failed("eof".into()));
        assert_eq!(Outcome::of([None, None]), Outcome::Through);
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

    /// A tablet that connects over the network may be on a cable too:
    /// cleared, the pace lets every device out at the next look, once.
    #[test]
    fn a_cleared_pace_lets_every_device_out_once() {
        let pace = Pace::<u64>::default();
        let t0 = Instant::now();
        let soon = t0 + Duration::from_millis(500);
        assert!(pace.due_at(1, true, t0));
        assert!(pace.due_at(2, true, t0));
        assert!(!pace.due_at(1, true, soon));
        pace.clear();
        assert!(pace.due_at(1, true, soon));
        assert!(pace.due_at(2, true, soon));
        assert!(!pace.due_at(1, true, soon + Duration::from_millis(100)));
    }
}

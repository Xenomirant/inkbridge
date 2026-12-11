//! Everything a tablet app does around a session, the same on every
//! client: its identity, the paired computers, and getting connected by
//! whatever link works: the network (QUIC, TCP, `adb reverse`) and the
//! platform's USB link (tethering on Android, `usbmuxd` on iPad), tried at
//! once, the cable preferred. Also waiting for a computer on the cable,
//! reconnecting, and moving a session onto the cable. Apps keep their UI,
//! video and input reading.

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ib_transport::{Fingerprint, Identity, PairingOffer};

use crate::{ClientScreen, DeviceIdentity, InkbridgeError, KeepAlive, Session};

/// A computer this tablet has paired with.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, uniffi::Record)]
pub struct PairedHost {
    /// The pairing code: addresses, fingerprint and secret.
    pub code: String,
    pub name: String,
    /// The computer's certificate fingerprint (hex): its identity.
    pub fingerprint: String,
    /// Last successful connection, milliseconds since the Unix epoch.
    pub last_used_ms: u64,
}

/// A pairing unused for this long is forgotten (the host does the same).
const EXPIRY_MS: u64 = 90 * 24 * 60 * 60 * 1000;

/// Paired computers, most recently used first, without expired ones.
fn current(mut hosts: Vec<PairedHost>, now_ms: u64) -> Vec<PairedHost> {
    hosts.retain(|h| now_ms.saturating_sub(h.last_used_ms) < EXPIRY_MS);
    hosts.sort_by_key(|h| std::cmp::Reverse(h.last_used_ms));
    hosts
}

/// The list with `host` added or refreshed, first.
fn remember(hosts: Vec<PairedHost>, host: PairedHost) -> Vec<PairedHost> {
    let mut list: Vec<PairedHost> = hosts
        .into_iter()
        .filter(|h| h.fingerprint != host.fingerprint)
        .collect();
    list.insert(0, host);
    list
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// How this platform's USB cable carries a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UsbLink {
    None,
    /// Android USB tethering: the computer dials the tablet's address on
    /// the tethering interface.
    Tethering,
    /// iPad: the computer dials through `usbmuxd`.
    Usbmux,
}

impl UsbLink {
    fn platform() -> Self {
        if cfg!(target_os = "ios") {
            Self::Usbmux
        } else if cfg!(target_os = "android") {
            Self::Tethering
        } else {
            Self::None
        }
    }

    /// Where `adb reverse` (the computer's Advanced option) would bring
    /// the computer: this tablet's own loopback, at the computer's port.
    /// Not on an iPad, whose own cable listener is there ([`crate::listen_usbmux`]):
    /// dialling it would end that wait with a handshake between two clients.
    fn adb_reverse(self, offer: &PairingOffer) -> Option<std::net::SocketAddr> {
        match self {
            Self::Usbmux => None,
            Self::Tethering | Self::None => offer
                .addrs
                .first()
                .map(|a| std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, a.port()))),
        }
    }
}

/// A USB link that can carry a session now.
#[derive(Debug, Clone, Copy)]
enum Cable {
    /// Listen on the tablet's address on the tethering interface.
    Tether(std::net::IpAddr),
    Usbmux,
}

/// How long a connection over the network waits, unused, for the cable
/// when the cable is likely there ([`Client::head_start`]), counted from
/// the start of the race. Taking the cable from the start means one
/// session on the computer, not one over Wi-Fi that the cable replaces a
/// moment later.
///
/// The computer looks at the cable every second, and at once when this
/// tablet connects over the network (`ib-host`'s `CableLink::hurry`),
/// also while another tablet's session runs. A look waits for the dial
/// before it, though: on Android tethering with nothing listening (the
/// pad was left), the computer's QUIC dial gets no answer and runs to its
/// 1.5 s timeout. Then the cable may answer up to about a second after the tap
/// (QUIC sends its first packet again after about a second, which the
/// tablet now answers), plus the handshake. Not measured on the devices:
/// 2 s leaves a margin.
const CABLE_HEAD_START: Duration = Duration::from_secs(2);

/// How long connecting waits for the computer, on the cable and on the
/// network: also a dropped session's reconnect, whatever the pad's loop
/// interval. The network's dials alone take seconds (3 s per address), and
/// a cable that stopped listening sooner refused the computer for the
/// rest of the attempt.
const CONNECT_WAIT: Duration = Duration::from_secs(8);

/// The connection a cable listener accepted, or why there is none.
type Listened<'a> =
    Pin<Box<dyn Future<Output = Result<(KeepAlive, Connection), InkbridgeError>> + 'a>>;

/// Waits for the computer to dial this tablet over a USB link: the
/// platform's listeners ([`PlatformCable`]), or a fake in tests.
trait CableListener: Send + Sync {
    /// Waits up to `wait` on `cable` for any of the computers `hosts`; the
    /// connection's peer fingerprint says which one dialled.
    fn listen<'a>(
        &'a self,
        cable: Cable,
        identity: &'a Identity,
        hosts: &'a [Fingerprint],
        wait: Duration,
    ) -> Listened<'a>;
}

/// `usbmuxd` on iPad, the tethering interface on Android.
#[derive(Debug)]
struct PlatformCable;

impl CableListener for PlatformCable {
    fn listen<'a>(
        &'a self,
        cable: Cable,
        identity: &'a Identity,
        hosts: &'a [Fingerprint],
        wait: Duration,
    ) -> Listened<'a> {
        Box::pin(async move {
            match cable {
                Cable::Usbmux => crate::listen_usbmux(identity, hosts, wait).await,
                Cable::Tether(ip) => crate::listen_tether(identity, ip, hosts, wait).await,
            }
        })
    }
}

/// The tablet's IPv4 address on a USB tethering interface, if one is up.
fn tether_address() -> Option<std::net::IpAddr> {
    const PREFIXES: [&str; 3] = ["rndis", "usb", "ncm"];
    if_addrs::get_if_addrs()
        .ok()?
        .into_iter()
        .filter(|i| PREFIXES.iter().any(|p| i.name.starts_with(p)) && !i.is_loopback())
        .map(|i| i.ip())
        .find(std::net::IpAddr::is_ipv4)
}

/// Who listens on the USB cable. Its port can be bound once, and the home
/// screen's wait ([`Client::wait_usb`]) holds it most of the time: a tap
/// on a computer stops that wait first, so the tap's own listener gets the
/// port and the computer's next dial reaches the connection the user asked
/// for (which may take the computer over), not the wait.
#[derive(Debug)]
struct CableTurn {
    slot: Mutex<()>,
    taps: tokio::sync::watch::Sender<u64>,
}

impl CableTurn {
    fn new() -> Self {
        Self {
            slot: Mutex::new(()),
            taps: tokio::sync::watch::Sender::new(0),
        }
    }

    /// For a wait the app started on its own: changes when the user taps
    /// a computer from now on.
    fn taps(&self) -> tokio::sync::watch::Receiver<u64> {
        self.taps.subscribe()
    }

    /// The cable, once whoever listens there is done.
    fn take(&self) -> std::sync::MutexGuard<'_, ()> {
        self.slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A tap: stops a wait the app started on its own, then takes the
    /// cable.
    fn claim(&self) -> std::sync::MutexGuard<'_, ()> {
        self.taps.send_modify(|n| *n = n.wrapping_add(1));
        self.take()
    }
}

/// Ends when `taps` sees a tap (or never, without one to watch).
async fn tapped(taps: Option<tokio::sync::watch::Receiver<u64>>) {
    match taps {
        Some(mut taps) => {
            if taps.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
        None => std::future::pending().await,
    }
}

/// A connection attempt the user can stop (the Cancel button of the
/// connecting or reconnecting screen). Make one per attempt, pass it to
/// [`Client::connect`] or [`Client::better_session`], and call
/// [`cancel`](Self::cancel) from any thread: the call returns at once,
/// and so does every later call given the same attempt.
#[derive(Debug, uniffi::Object)]
pub struct Attempt {
    /// For waits on the network (async).
    stop: tokio::sync::watch::Sender<bool>,
    /// The tablet code to show, once the computer doesn't answer
    /// ([`Attempt::tablet_code`]).
    code: Mutex<Option<String>>,
    /// For the blocking pause at the end of a fruitless look.
    stopped: Mutex<bool>,
    wake: Condvar,
}

#[uniffi::export]
impl Attempt {
    #[uniffi::constructor]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            stop: tokio::sync::watch::Sender::new(false),
            code: Mutex::new(None),
            stopped: Mutex::new(false),
            wake: Condvar::new(),
        })
    }

    /// Stops the attempt: a connection it was making is closed, and the
    /// call that made it returns [`InkbridgeError::Cancelled`] (or `None`).
    pub fn cancel(&self) {
        *self
            .stopped
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        self.wake.notify_all();
        self.stop.send_replace(true);
    }

    /// The tablet code to show while connecting, once the computer hasn't
    /// answered for a few seconds (ADR-0017): "On the computer, enter
    /// K7Q4-MZP2". A firewall on the computer can keep this tablet from
    /// reaching it; the computer can still reach the tablet once its user
    /// types the code (in the Inkbridge app, or `inkbridge-host
    /// --tablet-code`). `None` until then; poll it while
    /// [`Client::connect`] runs.
    pub fn tablet_code(&self) -> Option<String> {
        self.code
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn is_cancelled(&self) -> bool {
        *self
            .stopped
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Attempt {
    pub(crate) fn show_code(&self, code: String) {
        *self
            .code
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(code);
    }

    /// Ends once the attempt is cancelled (at once if it was).
    pub(crate) async fn cancelled(&self) {
        let mut stop = self.stop.subscribe();
        // The sender lives as long as `self`: this can't fail.
        let _ = stop.wait_for(|stopped| *stopped).await;
    }

    /// Runs `work` unless the attempt is cancelled first.
    pub(crate) async fn unless_cancelled<T>(
        &self,
        work: impl std::future::Future<Output = Result<T, InkbridgeError>>,
    ) -> Result<T, InkbridgeError> {
        tokio::select! {
            biased;
            () = self.cancelled() => Err(InkbridgeError::cancelled()),
            done = work => done,
        }
    }

    /// Sleeps for `wait`, or less if the attempt is cancelled meanwhile.
    fn pause(&self, wait: Duration) {
        let stopped = self
            .stopped
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = self
            .wake
            .wait_timeout_while(stopped, wait, |stopped| !*stopped);
    }
}

/// The app's settings, the same on every client.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Settings {
    /// Local ink: the short trail drawn at once behind the pen tip
    /// ([`crate::InkTrail`]).
    ink_preview: bool,
    /// One-finger touch: where the computer takes real touch, a finger
    /// touches it directly while no pen is near
    /// ([`crate::PenInput::set_finger_touch`]).
    finger_touch: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            ink_preview: true,
            finger_touch: true,
        }
    }
}

/// The tablet's side of Inkbridge: create one at app start.
#[derive(uniffi::Object)]
pub struct Client {
    dir: PathBuf,
    device_name: String,
    identity: Mutex<DeviceIdentity>,
    hosts: Mutex<Vec<PairedHost>>,
    settings: Mutex<Settings>,
    link: UsbLink,
    /// Finds the tethering interface ([`tether_address`]; tests replace it).
    tether: fn() -> Option<std::net::IpAddr>,
    cable_turn: CableTurn,
    /// The user left the pad on purpose ([`Client::pause_cable`]): the
    /// home screen's cable wait connects nothing by itself until a tap.
    cable_paused: AtomicBool,
    /// Listens on the cable ([`PlatformCable`]; tests replace it).
    listener: Box<dyn CableListener>,
    /// Per computer, while the app runs: whether it reached this tablet
    /// over the cable last time (`true`), or kept silent there through a
    /// head start (`false`). See [`Client::head_start`].
    cable_heard: Mutex<HashMap<Fingerprint, bool>>,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

fn io_error(e: impl std::fmt::Display) -> InkbridgeError {
    InkbridgeError::storage(e)
}

#[uniffi::export]
impl Client {
    /// Opens the app's data in `data_dir` (created if missing): this
    /// tablet's identity, made on first use, and the paired computers.
    /// `device_name` is what computers show for this tablet.
    #[uniffi::constructor]
    pub fn new(data_dir: String, device_name: String) -> Result<Arc<Self>, InkbridgeError> {
        Self::open(data_dir.into(), device_name, UsbLink::platform())
    }

    /// Whether the pad draws local ink (on unless turned off).
    pub fn ink_preview(&self) -> bool {
        self.settings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .ink_preview
    }

    /// Turns local ink on or off, for this and later sessions.
    pub fn set_ink_preview(&self, on: bool) -> Result<(), InkbridgeError> {
        self.change_settings(|s| s.ink_preview = on)
    }

    /// Whether a finger touches the computer directly while no pen is
    /// near, where the computer takes real touch (on unless turned off).
    /// Passed to [`crate::PenInput::set_finger_touch`].
    pub fn finger_touch(&self) -> bool {
        self.settings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .finger_touch
    }

    /// Turns one-finger touch on or off, for this and later sessions.
    pub fn set_finger_touch(&self, on: bool) -> Result<(), InkbridgeError> {
        self.change_settings(|s| s.finger_touch = on)
    }

    /// The identity computers know this tablet by.
    pub fn identity(&self) -> DeviceIdentity {
        self.identity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Moves an identity made by an earlier version of the app into the
    /// core, so paired computers still know this tablet.
    pub fn import_identity(&self, identity: DeviceIdentity) -> Result<(), InkbridgeError> {
        save_identity(&self.dir, &identity)?;
        *self
            .identity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = identity;
        Ok(())
    }

    /// Adds a computer paired by an earlier version of the app.
    pub fn import_host(
        &self,
        code: String,
        name: String,
        last_used_ms: u64,
    ) -> Result<(), InkbridgeError> {
        let offer = PairingOffer::parse(&code).map_err(|e| InkbridgeError::invalid_code(&e))?;
        let host = PairedHost {
            code,
            name,
            fingerprint: offer.fingerprint.to_hex(),
            last_used_ms,
        };
        self.update_hosts(|list| remember(list, host))
    }

    /// Paired computers, most recently used first.
    pub fn paired_hosts(&self) -> Vec<PairedHost> {
        let list = self.hosts.lock().map_or_default(|g| g.clone());
        let now = current(list.clone(), now_ms());
        if now != list {
            let _ = self.update_hosts(|_| now.clone());
        }
        now
    }

    pub fn forget(&self, fingerprint: String) -> Result<(), InkbridgeError> {
        self.update_hosts(|list| {
            list.into_iter()
                .filter(|h| h.fingerprint != fingerprint)
                .collect()
        })
    }

    /// Connects (and pairs, with `pair`) by whatever link answers first:
    /// the network, or the USB cable. When the cable is likely there, the
    /// network waits up to 2 s for it, so the computer starts one
    /// session. Blocks for up to about 10 s; call from a background
    /// thread. Remembers the computer on success.
    ///
    /// For the user's own request (a tap on the computer, a scanned code):
    /// if another tablet is using the computer, this one takes it over.
    ///
    /// [`Attempt::cancel`] stops it: then it returns
    /// [`InkbridgeError::Cancelled`] at once and leaves no session open.
    pub fn connect(
        &self,
        code: String,
        pair: bool,
        screen: ClientScreen,
        attempt: Arc<Attempt>,
    ) -> Result<Arc<Session>, InkbridgeError> {
        // The user asks for a computer: the cable may connect by itself again.
        self.cable_paused.store(false, Ordering::Relaxed);
        let session = {
            let _cable = self.cable_turn.claim();
            if attempt.is_cancelled() {
                return Err(InkbridgeError::cancelled());
            }
            self.race(&code, pair, screen, CONNECT_WAIT, true, Some(&attempt))?
        };
        let session = kept_unless_cancelled(session, &attempt)?;
        self.connected(&code, &session);
        Ok(session)
    }

    /// Connects to a paired computer on the app's own account (say, to
    /// bring back a pad that was open when the system stopped the app), by
    /// whatever link answers first. Like [`Client::connect`], but never
    /// takes the computer from another tablet: then it fails at once with
    /// [`InkbridgeError::Busy`] ("In use by iPad."). Blocks for up to about
    /// 10 s; call from a background thread. [`Attempt::cancel`] stops it
    /// as it stops [`Client::connect`].
    pub fn reconnect(
        &self,
        code: String,
        screen: ClientScreen,
        attempt: Arc<Attempt>,
    ) -> Result<Arc<Session>, InkbridgeError> {
        let session = {
            let _cable = self.cable_turn.take();
            if attempt.is_cancelled() {
                return Err(InkbridgeError::cancelled());
            }
            self.race(&code, false, screen, CONNECT_WAIT, false, Some(&attempt))?
        };
        let session = kept_unless_cancelled(session, &attempt)?;
        self.connected(&code, &session);
        Ok(session)
    }

    /// The user left the pad on purpose (the pad's Computers, Back or
    /// Cancel): until the user taps a computer ([`Client::connect`]), the
    /// home screen's cable wait ([`Client::wait_usb`]) connects nothing by
    /// itself, so the pad doesn't open again the moment the computer dials.
    /// Lasts while the app runs. A pad left because another tablet took the
    /// computer over is not paused: it gets the computer back once free.
    pub fn pause_cable(&self) {
        self.cable_paused.store(true, Ordering::Relaxed);
    }

    /// Whether the cable waits for a tap ([`Client::pause_cable`]), for the
    /// home screen to say so.
    pub fn cable_paused(&self) -> bool {
        self.cable_paused.load(Ordering::Relaxed)
    }

    /// Waits up to `timeout_ms` for a paired computer to connect over the
    /// USB cable (it dials the tablet), listening for all of them at once.
    /// `None`
    /// after about `timeout_ms` if none did, there is no cable link (say,
    /// on Wi-Fi), or this platform has no USB link. Blocks. Never takes
    /// the computer from another tablet.
    ///
    /// While the cable is paused ([`Client::pause_cable`]) it only waits.
    pub fn wait_usb(&self, screen: ClientScreen, timeout_ms: u32) -> Option<Arc<Session>> {
        let wait = Duration::from_millis(u64::from(timeout_ms));
        if self.cable_paused() {
            std::thread::sleep(wait);
            return None;
        }
        let started = std::time::Instant::now();
        let taps = self.cable_turn.taps();
        let hosts = self.paired_hosts();
        let cable = self.cable_turn.take();
        // A tap while this waited for the cable: it goes first.
        let tapped = taps.has_changed().unwrap_or(true);
        if !hosts.is_empty() && !tapped {
            let codes: Vec<String> = hosts.iter().map(|h| h.code.clone()).collect();
            let left = wait.saturating_sub(started.elapsed());
            match self.cable(&codes, screen, left, Some(taps), None) {
                Ok((code, session)) => {
                    let name = hosts.iter().find(|h| h.code == code).map(|h| &h.name);
                    tracing::info!(host = ?name, "the computer connected over the cable");
                    self.connected(&code, &session);
                    return Some(session);
                }
                // Nobody dialled in time: the usual outcome, every wait.
                Err(InkbridgeError::Unreachable(_)) => {}
                Err(e) => tracing::debug!("waiting on the cable: {e}"),
            }
        }
        drop(cable);
        // Don't let a caller's loop spin when there is no cable link or
        // listening fails at once.
        std::thread::sleep(wait.saturating_sub(started.elapsed()));
        None
    }

    /// Keeps a session going, called in a loop while the pad shows: if
    /// `current` dropped, reconnects by any link; if it runs over the
    /// network, moves it onto the USB cable when the computer answers
    /// there. Returns the new session to use, or `None` after about
    /// `timeout_ms` if there is nothing better; a reconnect waits for the
    /// computer as long as [`Client::reconnect`] (8 s) if `timeout_ms` is
    /// shorter. Blocks. Never takes the computer from another tablet.
    ///
    /// Once `attempt` is cancelled (the user stopped reconnecting), returns
    /// `None` at once and leaves no new session open.
    pub fn better_session(
        &self,
        current: Arc<Session>,
        screen: ClientScreen,
        timeout_ms: u32,
        attempt: Arc<Attempt>,
    ) -> Option<Arc<Session>> {
        if attempt.is_cancelled() {
            return None;
        }
        let wait = Duration::from_millis(u64::from(timeout_ms));
        let started = std::time::Instant::now();
        let fingerprint = current.host_fingerprint().to_hex();
        let code = self
            .paired_hosts()
            .into_iter()
            .find(|h| h.fingerprint == fingerprint)
            .map(|h| h.code);
        let better = match code {
            // Another tablet took the computer over: getting it back is the
            // user's call.
            _ if current.taken_over() => None,
            Some(code) if !current.is_connected() => {
                let _cable = self.cable_turn.take();
                let left = wait.max(CONNECT_WAIT).saturating_sub(started.elapsed());
                self.race(&code, false, screen, left, false, Some(&attempt))
                    .and_then(|s| kept_unless_cancelled(s, &attempt))
                    .inspect_err(|e| tracing::debug!("reconnecting failed: {e}"))
                    .ok()
                    .map(|s| (code, s))
            }
            Some(code) if !current.host().usb && self.link != UsbLink::None => {
                let _cable = self.cable_turn.take();
                let left = wait.saturating_sub(started.elapsed());
                self.cable(
                    std::slice::from_ref(&code),
                    screen,
                    left,
                    None,
                    Some(&attempt),
                )
                .and_then(|(_, s)| kept_unless_cancelled(s, &attempt))
                .ok()
                .map(|s| (code, s))
            }
            _ => None,
        };
        if let Some((code, session)) = better {
            tracing::info!(usb = session.host().usb, "the pad has a new session");
            self.connected(&code, &session);
            return Some(session);
        }
        // Don't let a caller's loop spin when attempts fail at once.
        attempt.pause(wait.saturating_sub(started.elapsed()));
        None
    }
}

impl Client {
    /// Changes the settings and saves them; unchanged if saving fails.
    fn change_settings(&self, change: impl FnOnce(&mut Settings)) -> Result<(), InkbridgeError> {
        let mut settings = self
            .settings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut changed = settings.clone();
        change(&mut changed);
        let json = serde_json::to_vec_pretty(&changed).map_err(io_error)?;
        write_private(&self.dir.join(SETTINGS), &json)?;
        *settings = changed;
        Ok(())
    }

    pub(crate) fn open(
        dir: PathBuf,
        device_name: String,
        link: UsbLink,
    ) -> Result<Arc<Self>, InkbridgeError> {
        std::fs::create_dir_all(&dir).map_err(io_error)?;
        let identity = if let Some(i) = load_identity(&dir) {
            i
        } else {
            let fresh = crate::generate_identity()?;
            save_identity(&dir, &fresh)?;
            fresh
        };
        let hosts = std::fs::read(dir.join(HOSTS))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let settings = std::fs::read(dir.join(SETTINGS))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Ok(Arc::new(Self {
            dir,
            device_name,
            identity: Mutex::new(identity),
            hosts: Mutex::new(hosts),
            settings: Mutex::new(settings),
            link,
            tether: tether_address,
            cable_turn: CableTurn::new(),
            cable_paused: AtomicBool::new(false),
            listener: Box::new(PlatformCable),
            cable_heard: Mutex::new(HashMap::new()),
        }))
    }

    fn update_hosts(
        &self,
        f: impl FnOnce(Vec<PairedHost>) -> Vec<PairedHost>,
    ) -> Result<(), InkbridgeError> {
        let mut guard = self
            .hosts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let list = f(std::mem::take(&mut *guard));
        let json = serde_json::to_vec_pretty(&list).map_err(io_error)?;
        write_private(&self.dir.join(HOSTS), &json)?;
        *guard = list;
        Ok(())
    }

    fn connected(&self, code: &str, session: &Session) {
        let host = session.host();
        if let Ok(offer) = PairingOffer::parse(code) {
            let entry = PairedHost {
                code: code.to_owned(),
                name: host.name,
                fingerprint: offer.fingerprint.to_hex(),
                last_used_ms: now_ms(),
            };
            let _ = self.update_hosts(|list| remember(list, entry));
        }
    }

    /// This platform's USB link, if it can carry a session now: there is
    /// one, and on Android a tethering interface is up.
    fn cable_link(&self) -> Option<Cable> {
        match self.link {
            UsbLink::None => None,
            UsbLink::Tethering => (self.tether)().map(Cable::Tether),
            UsbLink::Usbmux => Some(Cable::Usbmux),
        }
    }

    /// How long the network gives the cable to answer first
    /// ([`CABLE_HEAD_START`]), or `None` (no wait at all) when there is no
    /// cable link or `host` isn't likely on it. Likely means that it reached
    /// this tablet over the cable last time, or, never heard either way,
    /// that an Android tethering interface is up (a cable to a computer).
    /// An iPad can't tell that a cable is plugged in, so it waits only once
    /// the computer has dialled it there. A cable that kept silent through
    /// a head start gets none until the computer dials it again.
    fn head_start(&self, cable: Option<Cable>, host: Fingerprint) -> Option<Duration> {
        let cable = cable?;
        let heard = self
            .cable_heard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&host)
            .copied();
        heard
            .unwrap_or(matches!(cable, Cable::Tether(_)))
            .then_some(CABLE_HEAD_START)
    }

    /// Remembers whether `host` answered on the cable.
    fn heard_cable(&self, host: Fingerprint, answered: bool) {
        self.cable_heard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(host, answered);
    }

    /// Waits for any of the computers `hosts` on the USB link
    /// ([`Client::cable_link`]).
    async fn listen_cable(
        &self,
        cable: Option<Cable>,
        identity: &Identity,
        hosts: &[Fingerprint],
        wait: Duration,
    ) -> Result<(KeepAlive, Connection), InkbridgeError> {
        match cable {
            Some(cable) => self.listener.listen(cable, identity, hosts, wait).await,
            None => Err(InkbridgeError::no_cable()),
        }
    }

    fn identity_for_transport(&self) -> Identity {
        let id = self.identity();
        Identity::from_der(id.cert_der, id.key_der)
    }

    /// The network and the USB cable at once, the cable preferred
    /// ([`prefer_cable`] with [`Client::head_start`]). The handshake, and
    /// pairing, happen only on the link used, so the computer starts one
    /// session. `take_over`: see [`Session::establish`]. `stop` ends it
    /// early.
    fn race(
        &self,
        code: &str,
        pair: bool,
        screen: ClientScreen,
        wait: Duration,
        take_over: bool,
        stop: Option<&Attempt>,
    ) -> Result<Arc<Session>, InkbridgeError> {
        let offer = PairingOffer::parse(code).map_err(|e| InkbridgeError::invalid_code(&e))?;
        let cable = self.cable_link();
        let head_start = self.head_start(cable, offer.fingerprint);
        let runtime = crate::new_runtime()?;
        let identity = self.identity_for_transport();
        // The user's own request shows the tablet code if the computer
        // doesn't answer (ADR-0017); a reconnect only listens.
        let show_code = stop.filter(|_| take_over);
        let won = runtime.block_on(async {
            let network = first_ok(
                crate::dial_network(&offer, identity.clone(), self.link.adb_reverse(&offer)),
                crate::listen_network(&identity, offer.fingerprint, wait, show_code),
            );
            let hosts = [offer.fingerprint];
            let cable = self.listen_cable(cable, &identity, &hosts, wait);
            unless_stopped(stop, Box::pin(prefer_cable(network, cable, head_start))).await
        })?;
        let (keep, connection) = match won {
            Link::Cable { won, held } => {
                tracing::debug!(network_held = held.is_some(), "the cable answered first");
                self.heard_cable(offer.fingerprint, true);
                if let Some((_keep, unused)) = held {
                    unused.close("the USB cable answered");
                }
                won
            }
            Link::Network(won) => {
                tracing::debug!(?head_start, "the network answered first");
                if head_start.is_some() {
                    self.heard_cable(offer.fingerprint, false);
                }
                won
            }
        };
        let pairing = pair.then(|| (offer.secret.0, self.device_name.clone()));
        Session::establish(
            runtime,
            keep,
            connection,
            self.device_name.clone(),
            pairing,
            screen,
            take_over,
            stop,
        )
    }

    /// The USB cable only, for any of the computers `codes` (their pairing
    /// codes): whichever dials first gets the session, returned with its
    /// code. Fails at once, without starting a runtime, when there is no
    /// cable link. Stops listening when `taps` sees a tap, or `stop` is
    /// cancelled. The caller holds the cable ([`CableTurn`]).
    fn cable(
        &self,
        codes: &[String],
        screen: ClientScreen,
        wait: Duration,
        taps: Option<tokio::sync::watch::Receiver<u64>>,
        stop: Option<&Attempt>,
    ) -> Result<(String, Arc<Session>), InkbridgeError> {
        let offers: Vec<(&String, PairingOffer)> = codes
            .iter()
            .map(|code| PairingOffer::parse(code).map(|offer| (code, offer)))
            .collect::<Result<_, _>>()
            .map_err(|e| InkbridgeError::invalid_code(&e))?;
        let hosts: Vec<Fingerprint> = offers.iter().map(|(_, o)| o.fingerprint).collect();
        let cable = self.cable_link().ok_or_else(InkbridgeError::no_cable)?;
        let runtime = crate::new_runtime()?;
        let identity = self.identity_for_transport();
        let (keep, connection) = runtime.block_on(unless_stopped(stop, async {
            tokio::select! {
                listened = self.listen_cable(Some(cable), &identity, &hosts, wait) => listened,
                () = tapped(taps) => Err(InkbridgeError::no_cable()),
            }
        }))?;
        let computer = connection.peer_fingerprint();
        // The listener took only these computers' certificates.
        let (code, _) = offers
            .into_iter()
            .find(|(_, o)| o.fingerprint == computer)
            .ok_or_else(InkbridgeError::no_cable)?;
        self.heard_cable(computer, true);
        let session = Session::establish(
            runtime,
            keep,
            connection,
            self.device_name.clone(),
            None,
            screen,
            false,
            stop,
        )?;
        Ok((code.clone(), session))
    }
}

/// The first of `a` and `b` to succeed; if both fail, `a`'s error.
async fn first_ok<T, E>(
    a: impl Future<Output = Result<T, E>>,
    b: impl Future<Output = Result<T, E>>,
) -> Result<T, E> {
    tokio::pin!(a, b);
    let (mut a_failed, mut b_failed) = (None, false);
    loop {
        tokio::select! {
            r = &mut a, if a_failed.is_none() => match r {
                Ok(v) => return Ok(v),
                Err(e) if b_failed => return Err(e),
                Err(e) => a_failed = Some(e),
            },
            r = &mut b, if !b_failed => match r {
                Ok(v) => return Ok(v),
                Err(_) => match a_failed.take() {
                    Some(e) => return Err(e),
                    None => b_failed = true,
                },
            },
        }
    }
}

/// `work`, unless `stop` is cancelled first.
pub(crate) async fn unless_stopped<T>(
    stop: Option<&Attempt>,
    work: impl std::future::Future<Output = Result<T, InkbridgeError>>,
) -> Result<T, InkbridgeError> {
    match stop {
        Some(attempt) => attempt.unless_cancelled(work).await,
        None => work.await,
    }
}

/// `session`, unless `attempt` was cancelled as it started: then it is
/// closed.
fn kept_unless_cancelled(
    session: Arc<Session>,
    attempt: &Attempt,
) -> Result<Arc<Session>, InkbridgeError> {
    if attempt.is_cancelled() {
        session.disconnect();
        return Err(InkbridgeError::cancelled());
    }
    Ok(session)
}

use ib_transport::Connection;

/// Which link a race ([`prefer_cable`]) connected by.
#[derive(Debug, PartialEq, Eq)]
enum Link<T> {
    Network(T),
    /// The cable. `held` is a network connection made meanwhile and not
    /// used: close it.
    Cable {
        won: T,
        held: Option<T>,
    },
}

/// The network and the cable at once, the cable preferred. Without a
/// `head_start`, the first to connect is used. With one (counted from
/// now), a network connection made before it is over is held, unused, and
/// the cable is used instead if it answers by then. The network's is used
/// once the head start is over or the cable fails, and at once if it
/// connects after the head start. If both fail, the network's error (it
/// says more).
async fn prefer_cable<T>(
    network: impl Future<Output = Result<T, InkbridgeError>>,
    cable: impl Future<Output = Result<T, InkbridgeError>>,
    head_start: Option<Duration>,
) -> Result<Link<T>, InkbridgeError> {
    let until = head_start.map(|d| tokio::time::Instant::now() + d);
    tokio::pin!(network, cable);
    let (mut network_err, mut held, mut cable_done) = (None, None, false);
    loop {
        let holding = held.is_some();
        let head_start_over = async move {
            match until {
                Some(until) if holding => tokio::time::sleep_until(until).await,
                _ => std::future::pending().await,
            }
        };
        tokio::select! {
            r = &mut network, if network_err.is_none() && !holding => match r {
                Ok(v) if cable_done || until.is_none_or(|u| tokio::time::Instant::now() >= u) => {
                    return Ok(Link::Network(v));
                }
                Ok(v) => held = Some(v),
                Err(e) if cable_done => return Err(e),
                Err(e) => network_err = Some(e),
            },
            r = &mut cable, if !cable_done => {
                if let Ok(won) = r {
                    return Ok(Link::Cable { won, held });
                }
                if let Some(v) = held.take() {
                    return Ok(Link::Network(v));
                }
                if let Some(first) = network_err.take() {
                    return Err(first);
                }
                cable_done = true;
            }
            () = head_start_over => {
                if let Some(v) = held.take() {
                    return Ok(Link::Network(v));
                }
            }
        }
    }
}

const HOSTS: &str = "paired-computers.json";
const SETTINGS: &str = "settings.json";
const CERT: &str = "identity-cert.der";
const KEY: &str = "identity-key.der";

fn load_identity(dir: &std::path::Path) -> Option<DeviceIdentity> {
    Some(DeviceIdentity {
        cert_der: std::fs::read(dir.join(CERT)).ok()?,
        key_der: std::fs::read(dir.join(KEY)).ok()?,
    })
}

fn save_identity(dir: &std::path::Path, identity: &DeviceIdentity) -> Result<(), InkbridgeError> {
    write_private(&dir.join(CERT), &identity.cert_der)?;
    write_private(&dir.join(KEY), &identity.key_der)
}

/// Writes a file readable by this app only (where the OS has modes).
fn write_private(path: &std::path::Path, bytes: &[u8]) -> Result<(), InkbridgeError> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes).map_err(io_error)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)).map_err(io_error)?;
    }
    std::fs::rename(&tmp, path).map_err(io_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ib_protocol::{Capabilities, PenFeatures, Region, TransportKind, VideoCodec};
    use ib_session::{HostSettings, PairingStore};
    use ib_transport::{HostEndpoint, PairingSecret};
    use std::sync::atomic::AtomicUsize;

    fn host_entry(fp: &str, last_used_ms: u64) -> PairedHost {
        PairedHost {
            code: format!("code-{fp}"),
            name: fp.into(),
            fingerprint: fp.into(),
            last_used_ms,
        }
    }

    #[test]
    fn pairings_are_newest_first_one_per_computer_and_expire() {
        let day = 24 * 60 * 60 * 1000;
        let list = remember(
            vec![host_entry("pc", 10 * day)],
            host_entry("mac", 20 * day),
        );
        let list = remember(list, host_entry("pc", 30 * day));
        assert_eq!(
            list.iter().map(|h| h.name.as_str()).collect::<Vec<_>>(),
            ["pc", "mac"]
        );
        let now = 20 * day + EXPIRY_MS;
        assert_eq!(current(list.clone(), now).len(), 1, "mac expired");
        assert_eq!(current(list, now - 1).len(), 2);
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ib-client-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn the_ink_preview_is_on_until_turned_off_and_stays_off() {
        let dir = temp_dir("settings");
        let client = Client::open(dir.clone(), "Tablet".into(), UsbLink::None).unwrap();
        assert!(client.ink_preview());
        client.set_ink_preview(false).unwrap();
        drop(client);
        let again = Client::open(dir, "Tablet".into(), UsbLink::None).unwrap();
        assert!(!again.ink_preview());
    }

    #[test]
    fn finger_touch_is_on_until_turned_off_and_stays_off() {
        let dir = temp_dir("finger-touch");
        let client = Client::open(dir.clone(), "Tablet".into(), UsbLink::None).unwrap();
        assert!(client.finger_touch());
        client.set_finger_touch(false).unwrap();
        drop(client);
        let again = Client::open(dir, "Tablet".into(), UsbLink::None).unwrap();
        assert!(!again.finger_touch());
        assert!(again.ink_preview(), "the other settings are untouched");
    }

    #[test]
    fn settings_from_before_finger_touch_turn_it_on() {
        let dir = temp_dir("old-settings");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(SETTINGS), br#"{ "ink_preview": false }"#).unwrap();
        let client = Client::open(dir, "Tablet".into(), UsbLink::None).unwrap();
        assert!(client.finger_touch());
        assert!(!client.ink_preview());
    }

    #[test]
    fn the_identity_is_made_once_and_kept() {
        let dir = temp_dir("identity");
        let first = Client::open(dir.clone(), "Tablet".into(), UsbLink::None)
            .unwrap()
            .identity();
        let again = Client::open(dir.clone(), "Tablet".into(), UsbLink::None)
            .unwrap()
            .identity();
        assert_eq!(
            (first.cert_der, first.key_der),
            (again.cert_der, again.key_der)
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join(KEY))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "the key is the app's only");
        }
    }

    /// A host that pairs with the code's secret and serves sessions until
    /// dropped. Returns its pairing code.
    fn test_host() -> (String, tokio::runtime::Runtime) {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let code = runtime.block_on(async {
            let identity = Identity::generate().unwrap();
            let endpoint = HostEndpoint::bind(&identity, "127.0.0.1:0".parse().unwrap()).unwrap();
            let secret = PairingSecret::random();
            let offer = PairingOffer {
                addrs: vec![endpoint.local_addr().unwrap()],
                fingerprint: identity.fingerprint(),
                secret,
            };
            tokio::spawn(async move {
                let store = tokio::sync::Mutex::new(PairingStore::in_memory());
                while let Some(Ok(conn)) = endpoint.accept().await {
                    let Ok(mut ctl) = conn.accept_control().await else {
                        continue;
                    };
                    let _ = ib_session::host_handshake(
                        &mut ctl,
                        conn.peer_fingerprint(),
                        &test_settings(),
                        &store,
                        Some(secret),
                    )
                    .await;
                    // Keep the session's control stream open.
                    tokio::spawn(async move {
                        let _keep = conn;
                        while ctl.recv().await.is_ok() {}
                    });
                }
            });
            offer.to_uri()
        });
        (code, runtime)
    }

    /// A host that says "in use by Pad" to every tablet, pairs with the
    /// code's secret, starts a session for a tablet that takes over and
    /// then ends it: with "taken over by iPad" if `hand_over`, otherwise as
    /// a dropped connection. Records, per connection, whether the tablet
    /// took over.
    fn busy_host(hand_over: bool) -> (String, tokio::runtime::Runtime, Arc<Mutex<Vec<bool>>>) {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let answers = Arc::new(Mutex::new(Vec::new()));
        let seen = answers.clone();
        let code = runtime.block_on(async {
            let identity = Identity::generate().unwrap();
            let endpoint = HostEndpoint::bind(&identity, "127.0.0.1:0".parse().unwrap()).unwrap();
            let secret = PairingSecret::random();
            let offer = PairingOffer {
                addrs: vec![endpoint.local_addr().unwrap()],
                fingerprint: identity.fingerprint(),
                secret,
            };
            tokio::spawn(async move {
                let store = tokio::sync::Mutex::new(PairingStore::in_memory());
                while let Some(Ok(conn)) = endpoint.accept().await {
                    let Ok(mut ctl) = conn.accept_control().await else {
                        continue;
                    };
                    let peer = conn.peer_fingerprint();
                    let Ok((hello, _)) = ib_session::host_authenticate(
                        &mut ctl,
                        peer,
                        "Test host",
                        &store,
                        Some(secret),
                    )
                    .await
                    else {
                        continue;
                    };
                    let took = ib_session::host_ask_take_over(&mut ctl, "Pad")
                        .await
                        .unwrap_or(false);
                    seen.lock().unwrap().push(took);
                    if !took {
                        continue;
                    }
                    ib_session::host_hello(&mut ctl, &hello, &test_settings())
                        .await
                        .unwrap();
                    if hand_over {
                        let by = "iPad".to_owned();
                        let _ = ctl
                            .send(&ib_protocol::ControlMessage::TakenOver { by })
                            .await;
                        ctl.close_send().await;
                        // As the host does: the tablet closes once it has read it.
                        let wait = Duration::from_secs(1);
                        let _ = tokio::time::timeout(wait, conn.closed()).await;
                    } else {
                        // Let the session start before it drops.
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                    conn.close("session over");
                }
            });
            offer.to_uri()
        });
        (code, runtime, answers)
    }

    fn test_settings() -> HostSettings {
        HostSettings {
            host_name: "Test host".into(),
            caps: Capabilities {
                video_codecs: vec![VideoCodec::H264],
                max_width: 1920,
                max_height: 1080,
                max_fps: 60,
                pen: PenFeatures::default(),
            },
            region: Region {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            transport: TransportKind::Wifi,
        }
    }

    /// A tap on the computer takes it over from another tablet; a session
    /// that was taken over says by whom, and the core doesn't take the
    /// computer back on its own.
    #[test]
    fn a_tap_takes_over_and_a_taken_over_session_stays_ended() {
        let (code, _host, answers) = busy_host(true);
        let client = Client::open(temp_dir("take-over"), "Tablet".into(), UsbLink::None).unwrap();
        let session = client
            .connect(code.clone(), true, screen(), Attempt::new())
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while session.end_reason().is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(session.end_reason().as_deref(), Some("Taken over by iPad."));
        assert_eq!(session.taken_over_by().as_deref(), Some("iPad"));
        assert_eq!(
            session.taken_over_notice().as_deref(),
            Some("iPad is using Test host now.")
        );
        assert!(!session.is_connected());
        assert!(
            client
                .better_session(session, screen(), 300, Attempt::new())
                .is_none()
        );
        assert_eq!(*answers.lock().unwrap(), [true], "no automatic reconnect");
    }

    /// A host that pairs with the code's secret and, in each session, says
    /// the pen is on another tablet, then, once the tablet sent a
    /// `Viewport`, that it is back.
    fn pen_elsewhere_host() -> (String, tokio::runtime::Runtime) {
        use ib_protocol::ControlMessage;
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let code = runtime.block_on(async {
            let identity = Identity::generate().unwrap();
            let endpoint = HostEndpoint::bind(&identity, "127.0.0.1:0".parse().unwrap()).unwrap();
            let secret = PairingSecret::random();
            let offer = PairingOffer {
                addrs: vec![endpoint.local_addr().unwrap()],
                fingerprint: identity.fingerprint(),
                secret,
            };
            tokio::spawn(async move {
                let store = tokio::sync::Mutex::new(PairingStore::in_memory());
                while let Some(Ok(conn)) = endpoint.accept().await {
                    let Ok(mut ctl) = conn.accept_control().await else {
                        continue;
                    };
                    let peer = conn.peer_fingerprint();
                    let settings = test_settings();
                    let handshake =
                        ib_session::host_handshake(&mut ctl, peer, &settings, &store, Some(secret));
                    if handshake.await.is_err() {
                        continue;
                    }
                    tokio::spawn(async move {
                        let _keep = conn;
                        let elsewhere = ControlMessage::PenElsewhere { elsewhere: true };
                        let _ = ctl.send(&elsewhere).await;
                        while let Ok(msg) = ctl.recv().await {
                            if matches!(msg, ControlMessage::Viewport { .. }) {
                                let back = ControlMessage::PenElsewhere { elsewhere: false };
                                let _ = ctl.send(&back).await;
                            }
                        }
                    });
                }
            });
            offer.to_uri()
        });
        (code, runtime)
    }

    /// Waits up to 5 s for `done`.
    fn wait_until(done: impl Fn() -> bool) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !done() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        done()
    }

    /// The computer says the pen is on another tablet: the session says
    /// so, and the local ink draws nothing until the pen is back.
    #[test]
    fn local_ink_is_hidden_while_the_pen_is_on_another_tablet() {
        let (code, _host) = pen_elsewhere_host();
        let client =
            Client::open(temp_dir("pen-elsewhere"), "Tablet".into(), UsbLink::None).unwrap();
        let session = client
            .connect(code, true, screen(), Attempt::new())
            .unwrap();
        let ink = crate::InkTrail::new(session.clone(), true);
        assert!(
            wait_until(|| session.pen_elsewhere()),
            "told the pen is elsewhere"
        );
        assert!(ink.hidden());
        ink.pen_to(0.0, 0.0, 0.5);
        ink.pen_to(10.0, 0.0, 0.5);
        assert_eq!(ink.visible(), [], "a stroke that doesn't land isn't drawn");

        session.send_viewport(1920, 1200).unwrap();
        assert!(wait_until(|| !session.pen_elsewhere()), "the pen is back");
        assert!(!ink.hidden());
        ink.lift();
        ink.pen_to(0.0, 50.0, 0.5);
        ink.pen_to(10.0, 50.0, 0.5);
        assert!(!ink.visible().is_empty(), "ink again");
    }

    /// A host that pairs with the code's secret, says it takes real touch,
    /// and keeps every control message the tablet sends.
    fn native_touch_host() -> (
        String,
        tokio::runtime::Runtime,
        Arc<Mutex<Vec<ib_protocol::ControlMessage>>>,
    ) {
        use ib_protocol::ControlMessage;
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let heard = Arc::new(Mutex::new(Vec::new()));
        let code = runtime.block_on(async {
            let identity = Identity::generate().unwrap();
            let endpoint = HostEndpoint::bind(&identity, "127.0.0.1:0".parse().unwrap()).unwrap();
            let secret = PairingSecret::random();
            let offer = PairingOffer {
                addrs: vec![endpoint.local_addr().unwrap()],
                fingerprint: identity.fingerprint(),
                secret,
            };
            let heard = heard.clone();
            tokio::spawn(async move {
                let store = tokio::sync::Mutex::new(PairingStore::in_memory());
                while let Some(Ok(conn)) = endpoint.accept().await {
                    let Ok(mut ctl) = conn.accept_control().await else {
                        continue;
                    };
                    let peer = conn.peer_fingerprint();
                    let settings = test_settings();
                    let handshake =
                        ib_session::host_handshake(&mut ctl, peer, &settings, &store, Some(secret));
                    if handshake.await.is_err() {
                        continue;
                    }
                    let heard = heard.clone();
                    tokio::spawn(async move {
                        let _keep = conn;
                        let native = ControlMessage::TouchGestures { native: true };
                        let _ = ctl.send(&native).await;
                        while let Ok(msg) = ctl.recv().await {
                            heard.lock().unwrap().push(msg);
                        }
                    });
                }
            });
            offer.to_uri()
        });
        (code, runtime, heard)
    }

    /// The pad holds its session weakly: while the session lives, the pen's
    /// away timer still reaches it, so the computer hears the pen left and,
    /// a second after the pen, one finger touches it directly.
    #[test]
    fn the_pen_away_timer_reaches_a_live_session_and_frees_the_finger() {
        use ib_protocol::{ControlMessage, PenState, TouchPhase};
        let (code, _host, heard) = native_touch_host();
        let client =
            Client::open(temp_dir("pen-away-live"), "Tablet".into(), UsbLink::None).unwrap();
        let session = client
            .connect(code, true, screen(), Attempt::new())
            .unwrap();
        assert!(wait_until(|| session.native_touch()), "told of real touch");
        let input = crate::PenInput::new(session.clone());
        input.set_view(1920.0, 1200.0, 10.0);
        input.pen(vec![crate::RawPen {
            t_us: 0,
            x: 100.0,
            y: 100.0,
            pressure: 0.0,
            tilt: crate::RawTilt::None,
            rotation: 0.0,
            contact: crate::PenContact::Hover,
            eraser: false,
            barrel_button: false,
        }]);
        input.pen_away();
        let pen_left = || {
            heard.lock().unwrap().iter().any(|m| {
                matches!(m, ControlMessage::PenTransition(s) if s.state == PenState::OutOfRange)
            })
        };
        assert!(wait_until(pen_left), "the timer told the computer");

        let finger = crate::RawFinger {
            id: 7,
            x: 500.0,
            y: 500.0,
        };
        input.fingers(vec![finger], 1_100_000);
        let touched = || {
            heard.lock().unwrap().iter().any(|m| {
                matches!(m, ControlMessage::Touch(c)
                    if c.len() == 1 && c[0].phase == TouchPhase::Down)
            })
        };
        assert!(wait_until(touched), "the finger touches the computer");
    }

    /// Reconnects are the app's own doing: they don't take the computer
    /// from the tablet using it.
    #[test]
    fn a_reconnect_does_not_take_over() {
        let (code, _host, answers) = busy_host(false);
        let client =
            Client::open(temp_dir("no-take-over"), "Tablet".into(), UsbLink::None).unwrap();
        let session = client
            .connect(code, true, screen(), Attempt::new())
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while session.is_connected() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!session.is_connected());
        assert_eq!(session.end_reason(), None, "it just dropped");
        assert_eq!(session.taken_over_by(), None);
        assert_eq!(session.taken_over_notice(), None);
        assert!(
            client
                .better_session(session, screen(), 1500, Attempt::new())
                .is_none()
        );
        assert_eq!(*answers.lock().unwrap(), [true, false]);
    }

    /// Bringing a pad back after the app restarted is the app's own
    /// doing: it doesn't take the computer from the tablet using it. The
    /// pad's Cancel stops it like any connecting.
    #[test]
    fn a_restored_pad_does_not_take_over() {
        let (code, _host, answers) = busy_host(false);
        let client = Client::open(temp_dir("restore"), "Tablet".into(), UsbLink::None).unwrap();
        // Paired by a tap (which takes over); then the app restarts.
        drop(
            client
                .connect(code.clone(), true, screen(), Attempt::new())
                .unwrap(),
        );
        let restored = client.reconnect(code.clone(), screen(), Attempt::new());
        assert!(
            matches!(&restored, Err(InkbridgeError::Busy(by)) if by == "Pad"),
            "{restored:?}"
        );
        // The host notes the answer after replying to it.
        let deadline = std::time::Instant::now() + MS(2000);
        while answers.lock().unwrap().len() < 2 && std::time::Instant::now() < deadline {
            std::thread::sleep(MS(10));
        }
        assert_eq!(*answers.lock().unwrap(), [true, false]);

        let cancelled = Attempt::new();
        cancelled.cancel();
        assert!(matches!(
            client.reconnect(code, screen(), cancelled),
            Err(InkbridgeError::Cancelled(_))
        ));
        assert_eq!(*answers.lock().unwrap(), [true, false], "never dialled");
    }

    /// TCP and UDP sockets on one free loopback port that nobody answers.
    /// A port free for TCP may still be refused for UDP: taken, or (Windows)
    /// in a range the system reserves, refused as access denied. Another
    /// port is tried then.
    fn silent_sockets() -> (std::net::TcpListener, std::net::UdpSocket) {
        for _ in 0..50 {
            let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            match std::net::UdpSocket::bind(tcp.local_addr().unwrap()) {
                Ok(udp) => return (tcp, udp),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::AddrInUse | std::io::ErrorKind::PermissionDenied
                    ) => {}
                Err(e) => panic!("binding UDP: {e}"),
            }
        }
        panic!("no loopback port free for both TCP and UDP");
    }

    /// A computer that takes connections and never answers them (TCP
    /// accepted by the kernel, UDP read by nobody): connecting hangs until
    /// it times out. Keep the sockets for as long as it should hang.
    fn silent_code() -> (String, std::net::TcpListener, std::net::UdpSocket) {
        let (tcp, udp) = silent_sockets();
        let addr = tcp.local_addr().unwrap();
        let code = PairingOffer {
            addrs: vec![addr],
            fingerprint: Identity::generate().unwrap().fingerprint(),
            secret: PairingSecret::random(),
        }
        .to_uri();
        (code, tcp, udp)
    }

    /// `adb reverse` brings the computer to the tablet's own loopback, at
    /// the computer's port. On an iPad that is where its own cable listener
    /// waits for the computer (`usbmuxd` delivers there): dialling it ended
    /// that wait, so a reconnect never heard the computer on the cable.
    #[test]
    fn an_ipad_never_dials_its_own_cable_port() {
        let offer = PairingOffer {
            addrs: vec!["10.0.0.2:27840".parse().unwrap()],
            fingerprint: Identity::generate().unwrap().fingerprint(),
            secret: PairingSecret::random(),
        };
        assert_eq!(UsbLink::Usbmux.adb_reverse(&offer), None);
        let loopback = Some("127.0.0.1:27840".parse().unwrap());
        assert_eq!(UsbLink::Tethering.adb_reverse(&offer), loopback);
        assert_eq!(UsbLink::None.adb_reverse(&offer), loopback);
    }

    /// Cancel on the connecting screen: the call returns at once, also
    /// when the cancel came before it started.
    #[test]
    fn a_cancelled_connect_returns_at_once() {
        let (code, _tcp, _udp) = silent_code();
        let client = Client::open(temp_dir("cancel"), "Tablet".into(), UsbLink::None).unwrap();
        let attempt = Attempt::new();
        let started = std::time::Instant::now();
        let stopper = std::thread::spawn({
            let attempt = attempt.clone();
            move || {
                std::thread::sleep(Duration::from_millis(300));
                attempt.cancel();
            }
        });
        let result = client.connect(code.clone(), false, screen(), attempt.clone());
        let took = started.elapsed();
        stopper.join().unwrap();
        assert!(
            matches!(result, Err(InkbridgeError::Cancelled(_))),
            "{result:?}"
        );
        assert!(took < Duration::from_secs(2), "took {took:?}");
        assert!(attempt.is_cancelled());

        let early = Attempt::new();
        early.cancel();
        let started = std::time::Instant::now();
        assert!(matches!(
            client.connect(code, false, screen(), early),
            Err(InkbridgeError::Cancelled(_))
        ));
        assert!(started.elapsed() < Duration::from_millis(500));
        assert!(client.paired_hosts().is_empty(), "nothing remembered");
    }

    /// Cancel on the reconnecting screen: the look ends at once, and the
    /// keeper's next looks with the same attempt do nothing.
    #[test]
    fn a_cancelled_reconnect_returns_at_once() {
        let (code, _host) = test_host();
        let client = Client::open(temp_dir("cancel-re"), "Tablet".into(), UsbLink::None).unwrap();
        let session = client
            .connect(code, true, screen(), Attempt::new())
            .unwrap();
        session.disconnect();
        let attempt = Attempt::new();
        attempt.cancel();
        let started = std::time::Instant::now();
        assert!(
            client
                .better_session(session.clone(), screen(), 5000, attempt)
                .is_none()
        );
        assert!(started.elapsed() < Duration::from_millis(500));

        // Cancelled during the pause after a look that found nothing.
        let other = Client::open(temp_dir("cancel-pause"), "Tablet".into(), UsbLink::None).unwrap();
        let attempt = Attempt::new();
        let started = std::time::Instant::now();
        let stopper = std::thread::spawn({
            let attempt = attempt.clone();
            move || {
                std::thread::sleep(Duration::from_millis(300));
                attempt.cancel();
            }
        });
        // `session` belongs to a computer `other` doesn't know: nothing to
        // reconnect, so the look is the pause alone.
        assert!(
            other
                .better_session(session, screen(), 5000, attempt)
                .is_none()
        );
        stopper.join().unwrap();
        let took = started.elapsed();
        assert!(took < Duration::from_secs(2), "took {took:?}");
    }

    /// A computer the tablet can't reach (a firewall: its address in the
    /// code is silent) pairs once its user types the code the tablet shows
    /// (ADR-0017): the computer dials the tablet, and the tablet then says
    /// where it listens, for next time.
    #[test]
    fn a_computer_the_tablet_cant_reach_pairs_by_the_tablet_code() {
        use ib_protocol::ControlMessage;
        if crate::local_network_now().is_empty() {
            eprintln!("skipped: this machine has no local network address");
            return;
        }
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let identity = Identity::generate().unwrap();
        let secret = PairingSecret::random();
        let (silent_tcp, silent_udp) = silent_sockets();
        let code = PairingOffer {
            addrs: vec![silent_tcp.local_addr().unwrap()],
            fingerprint: identity.fingerprint(),
            secret,
        }
        .to_uri();
        let endpoint = runtime
            .block_on(async { HostEndpoint::bind(&identity, "0.0.0.0:0".parse().unwrap()) })
            .unwrap();

        let client = Client::open(temp_dir("tablet-code"), "Tablet".into(), UsbLink::None).unwrap();
        let attempt = Attempt::new();
        let connecting = std::thread::spawn({
            let (client, attempt) = (client.clone(), attempt.clone());
            move || client.connect(code, true, screen(), attempt)
        });
        assert!(
            wait_until(|| attempt.tablet_code().is_some()),
            "no code shown"
        );
        let shown = attempt.tablet_code().unwrap();
        let addr = ib_protocol::tablet_code::parse(&shown).unwrap();

        let reported = runtime.block_on(async {
            let conn = endpoint.dial_unpaired(addr.into()).await.unwrap();
            let mut ctl = conn.accept_control().await.unwrap();
            let store = tokio::sync::Mutex::new(PairingStore::in_memory());
            ib_session::host_handshake(
                &mut ctl,
                conn.peer_fingerprint(),
                &test_settings(),
                &store,
                Some(secret),
            )
            .await
            .unwrap();
            let reported = loop {
                if let ControlMessage::Addresses(a) = ctl.recv().await.unwrap() {
                    break a;
                }
            };
            (reported, conn, ctl)
        });
        let session = connecting.join().unwrap().unwrap();
        assert_eq!(client.paired_hosts().len(), 1, "the computer is remembered");
        assert!(
            reported.0.contains(&std::net::SocketAddr::from((
                *addr.ip(),
                ib_protocol::TABLET_PORT
            ))),
            "{:?} doesn't name {addr}",
            reported.0
        );
        session.disconnect();
        drop((silent_tcp, silent_udp));
    }

    fn screen() -> ClientScreen {
        ClientScreen {
            width: 1920,
            height: 1200,
            decode_long: 0,
            decode_short: 0,
        }
    }

    /// A paired computer that is never reached: a valid code only.
    fn unreachable_code() -> String {
        PairingOffer {
            addrs: vec!["127.0.0.1:9".parse().unwrap()],
            fingerprint: Identity::generate().unwrap().fingerprint(),
            secret: PairingSecret::random(),
        }
        .to_uri()
    }

    /// A tap on a computer stops the home screen's wait for the cable at
    /// once and gets the cable next; a wait that was about to listen sees
    /// the tap and doesn't.
    #[test]
    fn a_tap_stops_the_wait_for_the_cable_and_goes_first() {
        let turn = Arc::new(CableTurn::new());
        let waiter = std::thread::spawn({
            let turn = turn.clone();
            move || {
                let taps = turn.taps();
                let _cable = turn.take();
                let runtime = tokio::runtime::Runtime::new().unwrap();
                let started = std::time::Instant::now();
                runtime.block_on(async {
                    tokio::select! {
                        () = tokio::time::sleep(Duration::from_secs(5)) => {}
                        () = tapped(Some(taps)) => {}
                    }
                });
                started.elapsed()
            }
        });
        std::thread::sleep(Duration::from_millis(100));
        let late = turn.taps();
        let started = std::time::Instant::now();
        let cable = turn.claim();
        assert!(started.elapsed() < Duration::from_secs(2), "the tap waited");
        assert!(
            waiter.join().unwrap() < Duration::from_secs(2),
            "the wait went on"
        );
        drop(cable);
        assert!(late.has_changed().unwrap(), "a later wait sees the tap");
    }

    /// Counts the times a client asked for its cable link.
    static CABLE_LOOKUPS: AtomicUsize = AtomicUsize::new(0);

    fn counted_no_tether() -> Option<std::net::IpAddr> {
        CABLE_LOOKUPS.fetch_add(1, Ordering::SeqCst);
        None
    }

    /// After the user left the pad on purpose, the home screen's cable
    /// wait doesn't even look for the cable until the user taps a computer.
    #[test]
    fn a_pad_left_on_purpose_is_not_opened_again_by_the_cable() {
        let dir = temp_dir("cable-paused");
        let mut client = Client::open(dir, "Tablet".into(), UsbLink::Tethering).unwrap();
        Arc::get_mut(&mut client).unwrap().tether = counted_no_tether;
        let code = unreachable_code();
        client
            .import_host(code.clone(), "PC".into(), now_ms())
            .unwrap();
        assert!(!client.cable_paused());

        client.pause_cable();
        assert!(client.cable_paused());
        let started = std::time::Instant::now();
        assert!(client.wait_usb(screen(), 200).is_none());
        assert!(
            started.elapsed() >= Duration::from_millis(180),
            "a paused wait must still wait (the app calls it in a loop)"
        );
        assert_eq!(
            CABLE_LOOKUPS.load(Ordering::SeqCst),
            0,
            "looked for the cable"
        );

        // A tap (here cancelled at once) lets the cable connect by itself again.
        let attempt = Attempt::new();
        attempt.cancel();
        assert!(matches!(
            client.connect(code, false, screen(), attempt),
            Err(InkbridgeError::Cancelled(_))
        ));
        assert!(!client.cable_paused());
        assert!(client.wait_usb(screen(), 50).is_none());
        assert!(
            CABLE_LOOKUPS.load(Ordering::SeqCst) > 0,
            "the cable is watched again"
        );
    }

    #[test]
    fn waiting_for_usb_without_a_tethering_interface_takes_the_whole_wait() {
        let dir = temp_dir("no-tether");
        let mut client = Client::open(dir, "Tablet".into(), UsbLink::Tethering).unwrap();
        Arc::get_mut(&mut client).unwrap().tether = || None;
        client
            .import_host(unreachable_code(), "PC".into(), now_ms())
            .unwrap();
        assert!(client.cable_link().is_none());
        // On Wi-Fi the app calls this in a loop: it must not return at once.
        let started = std::time::Instant::now();
        assert!(client.wait_usb(screen(), 200).is_none());
        let took = started.elapsed();
        assert!(
            took >= Duration::from_millis(180),
            "returned after {took:?}"
        );
        assert!(took < Duration::from_secs(2), "took {took:?}");
    }

    #[test]
    fn connecting_pairs_remembers_the_computer_and_reconnects() {
        let (code, _host) = test_host();
        let dir = temp_dir("connect");
        let client = Client::open(dir.clone(), "Tablet".into(), UsbLink::None).unwrap();
        let session = client
            .connect(code.clone(), true, screen(), Attempt::new())
            .unwrap();
        assert_eq!(session.host().name, "Test host");
        let hosts = client.paired_hosts();
        assert_eq!((hosts.len(), hosts[0].name.as_str()), (1, "Test host"));
        // A new app start finds it again.
        let again = Client::open(dir, "Tablet".into(), UsbLink::None).unwrap();
        assert_eq!(again.paired_hosts(), hosts);
        // A live session on the network with no USB link: nothing better.
        assert!(
            client
                .better_session(session.clone(), screen(), 50, Attempt::new())
                .is_none()
        );
        // The session drops: better_session reconnects (already paired).
        session.disconnect();
        let fresh = client
            .better_session(session, screen(), 3000, Attempt::new())
            .expect("reconnected");
        assert!(fresh.is_connected());
    }

    /// Runs `race` on paused time: returns what it gave and how long it
    /// took on the clock.
    fn timed<T>(
        race: impl Future<Output = Result<Link<T>, InkbridgeError>>,
    ) -> (Result<Link<T>, InkbridgeError>, Duration) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        runtime.block_on(async {
            let started = tokio::time::Instant::now();
            let won = race.await;
            (won, started.elapsed())
        })
    }

    /// A link that connects (`Ok`) or fails (`Err`) after `ms`, or never
    /// does (`None`).
    async fn link(ms: Option<u64>, ok: bool) -> Result<&'static str, InkbridgeError> {
        let Some(ms) = ms else {
            return std::future::pending().await;
        };
        tokio::time::sleep(Duration::from_millis(ms)).await;
        if ok {
            Ok("connected")
        } else {
            Err(InkbridgeError::no_cable())
        }
    }

    const MS: fn(u64) -> Duration = Duration::from_millis;

    /// Without a cable likely there, the network is used as soon as it
    /// connects: no wait at all.
    #[test]
    fn without_a_head_start_the_first_link_wins() {
        let (won, took) = timed(prefer_cable(
            link(Some(40), true),
            link(Some(300), true),
            None,
        ));
        assert_eq!(won.unwrap(), Link::Network("connected"));
        assert_eq!(took, MS(40));
        let (won, took) = timed(prefer_cable(
            link(Some(400), true),
            link(Some(30), true),
            None,
        ));
        assert_eq!(
            won.unwrap(),
            Link::Cable {
                won: "connected",
                held: None
            }
        );
        assert_eq!(took, MS(30));
    }

    /// The cable answering within its head start is used, and the network's
    /// connection made before it is handed back unused.
    #[test]
    fn a_cable_answering_within_its_head_start_wins() {
        let race = prefer_cable(
            link(Some(40), true),
            link(Some(900), true),
            Some(CABLE_HEAD_START),
        );
        let (won, took) = timed(race);
        assert_eq!(
            won.unwrap(),
            Link::Cable {
                won: "connected",
                held: Some("connected")
            }
        );
        assert_eq!(took, MS(900));
    }

    /// On Android with the pad left, the computer's dial to the tethering
    /// address in flight at the tap may run to its 1.5 s timeout, and the
    /// cable answer about a second after the tap, plus the handshake and
    /// the other links' looks: still within the head start.
    #[test]
    fn a_cable_answering_after_a_missed_dial_still_wins() {
        let race = prefer_cable(
            link(Some(40), true),
            link(Some(1700), true),
            Some(CABLE_HEAD_START),
        );
        let (won, took) = timed(race);
        assert_eq!(
            won.unwrap(),
            Link::Cable {
                won: "connected",
                held: Some("connected")
            }
        );
        assert_eq!(took, MS(1700));
    }

    /// A silent cable holds the network up for the head start only; a
    /// failing one not even that; a network that connects after the head
    /// start is used at once.
    #[test]
    fn a_silent_cable_holds_the_network_up_for_the_head_start_only() {
        let silent = prefer_cable(
            link(Some(40), true),
            link(None, true),
            Some(CABLE_HEAD_START),
        );
        let (won, took) = timed(silent);
        assert_eq!(won.unwrap(), Link::Network("connected"));
        assert_eq!(took, CABLE_HEAD_START);

        let failing = prefer_cable(
            link(Some(40), true),
            link(Some(200), false),
            Some(CABLE_HEAD_START),
        );
        let (won, took) = timed(failing);
        assert_eq!(won.unwrap(), Link::Network("connected"));
        assert_eq!(took, MS(200));

        let late = prefer_cable(
            link(Some(2500), true),
            link(None, true),
            Some(CABLE_HEAD_START),
        );
        let (won, took) = timed(late);
        assert_eq!(won.unwrap(), Link::Network("connected"));
        assert_eq!(took, MS(2500));
    }

    /// With the network failing, the cable still has its whole wait; with
    /// both failing, the network's error is the one told.
    #[test]
    fn a_failed_network_leaves_the_cable_its_whole_wait() {
        let race = prefer_cable(
            link(Some(40), false),
            link(Some(5000), true),
            Some(CABLE_HEAD_START),
        );
        let (won, took) = timed(race);
        assert_eq!(
            won.unwrap(),
            Link::Cable {
                won: "connected",
                held: None
            }
        );
        assert_eq!(took, MS(5000));

        let network = async {
            tokio::time::sleep(MS(40)).await;
            Err::<&str, _>(InkbridgeError::unreachable(&[]))
        };
        let (won, _) = timed(prefer_cable(
            network,
            link(Some(300), false),
            Some(CABLE_HEAD_START),
        ));
        assert!(
            matches!(won, Err(InkbridgeError::Unreachable(_))),
            "{won:?}"
        );
    }

    /// A cable for tests: dials the computer's cable endpoint `to` after
    /// `after` (the other way round from a real cable, where the computer
    /// dials), or keeps silent for the whole wait (`None`). It connects
    /// only if the computer there is one listened for: it tries each.
    struct FakeCable {
        to: std::net::SocketAddr,
        after: Option<Duration>,
    }

    impl CableListener for FakeCable {
        fn listen<'a>(
            &'a self,
            _cable: Cable,
            identity: &'a Identity,
            hosts: &'a [Fingerprint],
            wait: Duration,
        ) -> Listened<'a> {
            Box::pin(async move {
                let Some(after) = self.after.filter(|a| *a < wait) else {
                    tokio::time::sleep(wait).await;
                    return Err(InkbridgeError::no_cable());
                };
                tokio::time::sleep(after).await;
                let endpoint = ib_transport::ClientEndpoint::new(identity.clone())
                    .map_err(InkbridgeError::connection)?;
                for &host in hosts {
                    if let Ok(conn) = endpoint.connect(self.to, host).await {
                        return Ok((KeepAlive::Client(endpoint), conn));
                    }
                }
                Err(InkbridgeError::no_cable())
            })
        }
    }

    /// Which link each session the host started came by, in order.
    type Started = Arc<Mutex<Vec<&'static str>>>;

    /// A host on the network and on a cable (its sessions there say USB)
    /// that pairs with the code's secret and serves sessions until dropped.
    /// Returns its pairing code (the network's address only), the cable
    /// endpoint's address, and the sessions it started.
    fn two_link_host() -> (
        String,
        std::net::SocketAddr,
        tokio::runtime::Runtime,
        Started,
    ) {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let started = Started::default();
        let (code, cable) = runtime.block_on(async {
            let identity = Identity::generate().unwrap();
            let wifi = HostEndpoint::bind(&identity, "127.0.0.1:0".parse().unwrap()).unwrap();
            let cable = HostEndpoint::bind(&identity, "127.0.0.1:0".parse().unwrap()).unwrap();
            let cable_addr = cable.local_addr().unwrap();
            let secret = PairingSecret::random();
            let offer = PairingOffer {
                addrs: vec![wifi.local_addr().unwrap()],
                fingerprint: identity.fingerprint(),
                secret,
            };
            let store = Arc::new(tokio::sync::Mutex::new(PairingStore::in_memory()));
            let usb = HostSettings {
                transport: TransportKind::Usb,
                ..test_settings()
            };
            tokio::spawn(serve(
                wifi,
                test_settings(),
                secret,
                store.clone(),
                "wifi",
                started.clone(),
            ));
            tokio::spawn(serve(cable, usb, secret, store, "cable", started.clone()));
            (offer.to_uri(), cable_addr)
        });
        (code, cable, runtime, started)
    }

    /// Serves `endpoint` for [`two_link_host`]: each connection on its own,
    /// so one held unused doesn't keep the next waiting.
    async fn serve(
        endpoint: HostEndpoint,
        settings: HostSettings,
        secret: PairingSecret,
        store: Arc<tokio::sync::Mutex<PairingStore>>,
        link: &'static str,
        started: Started,
    ) {
        while let Some(accepted) = endpoint.accept().await {
            let Ok(conn) = accepted else { continue };
            let (settings, store, started) = (settings.clone(), store.clone(), started.clone());
            tokio::spawn(async move {
                // A connection closed unused never opens its control stream.
                let Ok(mut ctl) = conn.accept_control().await else {
                    return;
                };
                let peer = conn.peer_fingerprint();
                let handshake =
                    ib_session::host_handshake(&mut ctl, peer, &settings, &store, Some(secret));
                if handshake.await.is_ok() {
                    started.lock().unwrap().push(link);
                }
                while ctl.recv().await.is_ok() {}
            });
        }
    }

    /// A client with `link` whose cable is `cable`; on Android with the
    /// tethering interface up.
    fn cable_client(name: &str, link: UsbLink, cable: FakeCable) -> Arc<Client> {
        let mut client = Client::open(temp_dir(name), "Tablet".into(), link).unwrap();
        let only = Arc::get_mut(&mut client).unwrap();
        only.tether = || Some(std::net::Ipv4Addr::LOCALHOST.into());
        only.listener = Box::new(cable);
        client
    }

    /// The bug seen with an iPad on a cable whose Wi-Fi also reaches the
    /// computer: a session over Wi-Fi, then a second one over the cable a
    /// second later. With the cable likely there and answering, the
    /// computer starts one session, over the cable.
    #[test]
    fn with_the_cable_answering_one_session_starts_over_it() {
        let (code, cable, _host, started) = two_link_host();
        let after = Some(MS(300));
        let client = cable_client(
            "prefer-cable",
            UsbLink::Tethering,
            FakeCable { to: cable, after },
        );
        let session = client
            .connect(code, true, screen(), Attempt::new())
            .unwrap();
        assert!(session.host().usb, "connected over the network");
        // Time for a stray session over the network to show.
        std::thread::sleep(MS(300));
        assert_eq!(*started.lock().unwrap(), ["cable"]);
    }

    /// Seen on the TB331FC: after a session over the cable ended, the pad's
    /// input objects still held the session (until collected), and with it
    /// its listener on the cable's port, which accepted nothing: the
    /// computer's dials there timed out and the next tap went over Wi-Fi.
    /// An ended session lets its endpoint go, however many hold it.
    #[test]
    fn an_ended_session_lets_its_link_go_while_still_held() {
        let (code, cable, _host, _started) = two_link_host();
        let client = cable_client(
            "let-go",
            UsbLink::Tethering,
            FakeCable {
                to: cable,
                after: None,
            },
        );
        let session = client
            .connect(code, true, screen(), Attempt::new())
            .unwrap();
        let still_held = session.clone();
        assert!(still_held.holds_link());
        session.disconnect();
        drop(session);
        let deadline = std::time::Instant::now() + MS(2000);
        while still_held.holds_link() && std::time::Instant::now() < deadline {
            std::thread::sleep(MS(10));
        }
        assert!(
            !still_held.holds_link(),
            "the endpoint outlived the session"
        );
    }

    /// The pad's input and ink objects don't keep an ended session alive
    /// (with its socket): the app's own handle decides. Input after that
    /// is dropped.
    #[test]
    fn the_pad_objects_do_not_keep_the_session() {
        let (code, cable, _host, _started) = two_link_host();
        let client = cable_client(
            "pad-objects",
            UsbLink::Tethering,
            FakeCable {
                to: cable,
                after: None,
            },
        );
        let session = client
            .connect(code, true, screen(), Attempt::new())
            .unwrap();
        let input = crate::PenInput::new(session.clone());
        let ink = crate::InkTrail::new(session.clone(), true);
        let weak = Arc::downgrade(&session);
        session.disconnect();
        drop(session);
        assert!(weak.upgrade().is_none(), "the pad objects kept the session");
        input.fingers(Vec::new(), 0);
        input.pen_away();
        assert!(!ink.hidden());
        assert_eq!(ink.visible(), []);
    }

    /// Without a cable link Wi-Fi isn't held up at all; nor on an iPad
    /// (which can't tell a cable is plugged in) before the computer has
    /// dialled it there.
    #[test]
    fn without_a_cable_wifi_is_not_held_up() {
        let (code, cable, _host, started) = two_link_host();
        let silent = || FakeCable {
            to: cable,
            after: None,
        };
        let mut no_tether = cable_client("no-cable", UsbLink::Tethering, silent());
        Arc::get_mut(&mut no_tether).unwrap().tether = || None;
        let clients = [
            cable_client("no-usb", UsbLink::None, silent()),
            no_tether,
            cable_client("ipad-unknown", UsbLink::Usbmux, silent()),
        ];
        for client in clients {
            let started_at = std::time::Instant::now();
            let session = client
                .connect(code.clone(), true, screen(), Attempt::new())
                .unwrap();
            let took = started_at.elapsed();
            assert!(!session.host().usb);
            assert!(took < CABLE_HEAD_START / 2, "took {took:?}");
        }
        assert_eq!(*started.lock().unwrap(), ["wifi", "wifi", "wifi"]);
    }

    /// A cable likely there that doesn't answer holds Wi-Fi up for the
    /// head start only, and once only: the next connection goes at once.
    #[test]
    fn a_silent_cable_holds_wifi_up_once_and_briefly() {
        let (code, cable, _host, started) = two_link_host();
        let silent = FakeCable {
            to: cable,
            after: None,
        };
        let client = cable_client("silent-cable", UsbLink::Tethering, silent);
        let started_at = std::time::Instant::now();
        let session = client
            .connect(code.clone(), true, screen(), Attempt::new())
            .unwrap();
        let took = started_at.elapsed();
        assert!(!session.host().usb);
        assert!(took >= CABLE_HEAD_START, "took {took:?}");
        assert!(took < CABLE_HEAD_START + MS(1000), "took {took:?}");
        session.disconnect();

        let started_at = std::time::Instant::now();
        let again = client.reconnect(code, screen(), Attempt::new()).unwrap();
        let took = started_at.elapsed();
        assert!(!again.host().usb);
        assert!(took < CABLE_HEAD_START / 2, "took {took:?}");
        assert_eq!(*started.lock().unwrap(), ["wifi", "wifi"]);
    }

    /// Cancel while Wi-Fi waits for the cable: the call returns at once and
    /// the computer starts no session.
    #[test]
    fn cancel_during_the_head_start_returns_at_once() {
        let (code, cable, _host, started) = two_link_host();
        let silent = FakeCable {
            to: cable,
            after: None,
        };
        let client = cable_client("cancel-head-start", UsbLink::Tethering, silent);
        let attempt = Attempt::new();
        let stopper = std::thread::spawn({
            let attempt = attempt.clone();
            move || {
                std::thread::sleep(MS(500));
                attempt.cancel();
            }
        });
        let started_at = std::time::Instant::now();
        let result = client.connect(code, true, screen(), attempt);
        let took = started_at.elapsed();
        stopper.join().unwrap();
        assert!(
            matches!(result, Err(InkbridgeError::Cancelled(_))),
            "{result:?}"
        );
        assert!(took < CABLE_HEAD_START, "took {took:?}");
        std::thread::sleep(MS(300));
        assert!(started.lock().unwrap().is_empty());
    }

    /// The pad's session drops where the network doesn't reach the
    /// computer (campus Wi-Fi): the keeper reconnects over the cable even
    /// when the computer dials there later than the keeper's interval. The
    /// network's dials take seconds; a cable that listened only for the
    /// interval refused the computer for the rest of each attempt.
    #[test]
    fn a_dropped_session_comes_back_over_the_cable_while_the_network_is_silent() {
        let (code, cable, _host, started) = two_link_host();
        let (silent_tcp, _silent_udp) = silent_sockets();
        let mut offer = PairingOffer::parse(&code).unwrap();
        offer.addrs = vec![silent_tcp.local_addr().unwrap()];
        let client = cable_client(
            "dropped-cable",
            UsbLink::Usbmux,
            FakeCable {
                to: cable,
                after: Some(MS(1000)),
            },
        );
        let first = client
            .connect(offer.to_uri(), true, screen(), Attempt::new())
            .unwrap();
        assert!(first.host().usb);
        first.disconnect();
        assert!(wait_until(|| !first.is_connected()), "the session ended");
        let back = client
            .better_session(first, screen(), 300, Attempt::new())
            .expect("back over the cable");
        assert!(back.host().usb);
        std::thread::sleep(MS(300));
        assert_eq!(*started.lock().unwrap(), ["cable", "cable"]);
    }

    /// With two computers paired, the home screen listened on the cable
    /// for one at a time, in turns: the computer on the cable was refused
    /// every other turn. It listens for every paired computer at once, and
    /// the first wait connects the one that dials.
    #[test]
    fn the_cable_waits_for_every_paired_computer_at_once() {
        let (code, cable, _host, started) = two_link_host();
        let client = cable_client(
            "cable-any",
            UsbLink::Usbmux,
            FakeCable {
                to: cable,
                after: Some(MS(1000)),
            },
        );
        let first = client
            .connect(code.clone(), true, screen(), Attempt::new())
            .unwrap();
        first.disconnect();
        assert!(wait_until(|| !first.is_connected()), "the session ended");
        client
            .import_host(unreachable_code(), "Other".into(), now_ms() + 60_000)
            .unwrap();
        let hosts = client.paired_hosts();
        assert_eq!(hosts.len(), 2);
        assert_ne!(
            hosts[0].code, code,
            "the computer on the cable comes second"
        );

        let session = client
            .wait_usb(screen(), 3000)
            .expect("the computer on the cable connects on the first wait");
        assert!(session.host().usb);
        std::thread::sleep(MS(300));
        assert_eq!(started.lock().unwrap().last(), Some(&"cable"));
    }

    /// An iPad learns its cable: its first session goes over Wi-Fi and
    /// moves onto the cable once the computer dials there; after the user
    /// leaves the pad, a tap starts one session, over the cable.
    #[test]
    fn an_ipad_connects_over_the_cable_once_the_computer_dialled_it_there() {
        let (code, cable, _host, started) = two_link_host();
        // Long enough that the network surely connects first, also on a
        // loaded test runner; within the head start and the wait below.
        let after = Some(MS(1000));
        let client = cable_client(
            "ipad-cable",
            UsbLink::Usbmux,
            FakeCable { to: cable, after },
        );
        let wifi = client
            .connect(code.clone(), true, screen(), Attempt::new())
            .unwrap();
        assert!(!wifi.host().usb, "never heard on the cable: no head start");
        let moved = client
            .better_session(wifi.clone(), screen(), 3000, Attempt::new())
            .expect("moved onto the cable");
        assert!(moved.host().usb);
        wifi.disconnect();
        client.pause_cable();
        moved.disconnect();

        let tapped = client
            .connect(code, false, screen(), Attempt::new())
            .unwrap();
        assert!(tapped.host().usb);
        std::thread::sleep(MS(300));
        assert_eq!(*started.lock().unwrap(), ["wifi", "cable", "cable"]);
    }
}

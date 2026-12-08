//! Everything a tablet app does around a session, the same on every
//! client: its identity, the paired computers, and getting connected by
//! whatever link works: the network (QUIC, TCP, `adb reverse`) and the
//! platform's USB link (tethering on Android, `usbmuxd` on iPad), tried at
//! once. Also waiting for a computer on the cable, reconnecting, and moving
//! a session onto the cable. Apps keep their UI, video and input reading.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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
}

/// A USB link that can carry a session now.
#[derive(Debug, Clone, Copy)]
enum Cable {
    /// Listen on the tablet's address on the tethering interface.
    Tether(std::net::IpAddr),
    Usbmux,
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
/// port and the computer's next dial reaches the connection that takes
/// over, not the wait, which would decline.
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

    pub fn is_cancelled(&self) -> bool {
        *self
            .stopped
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Attempt {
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
}

impl Default for Settings {
    fn default() -> Self {
        Self { ink_preview: true }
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
    /// Which paired computer waiting for USB listens for next.
    turn: AtomicUsize,
    cable_turn: CableTurn,
    /// The user left the pad on purpose ([`Client::pause_cable`]): the
    /// home screen's cable wait connects nothing by itself until a tap.
    cable_paused: AtomicBool,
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
        let mut settings = self
            .settings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut changed = settings.clone();
        changed.ink_preview = on;
        let json = serde_json::to_vec_pretty(&changed).map_err(io_error)?;
        write_private(&self.dir.join(SETTINGS), &json)?;
        *settings = changed;
        Ok(())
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
    /// the network, or the USB cable. Blocks for up to about 10 s; call
    /// from a background thread. Remembers the computer on success.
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
            let wait = Duration::from_secs(8);
            self.race(&code, pair, screen, wait, true, Some(&attempt))?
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
            let wait = Duration::from_secs(8);
            self.race(&code, false, screen, wait, false, Some(&attempt))?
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
    /// USB cable (it dials the tablet), taking turns between them. `None`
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
            let host = &hosts[self.turn.fetch_add(1, Ordering::Relaxed) % hosts.len()];
            let left = wait.saturating_sub(started.elapsed());
            let listened = self.cable(&host.code, false, screen, left, false, Some(taps), None);
            if let Ok(session) = listened {
                self.connected(&host.code, &session);
                return Some(session);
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
    /// `timeout_ms` if there is nothing better. Blocks. Never takes the
    /// computer from another tablet.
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
                let left = wait.saturating_sub(started.elapsed());
                self.race(&code, false, screen, left, false, Some(&attempt))
                    .and_then(|s| kept_unless_cancelled(s, &attempt))
                    .ok()
                    .map(|s| (code, s))
            }
            Some(code) if !current.host().usb && self.link != UsbLink::None => {
                let _cable = self.cable_turn.take();
                let left = wait.saturating_sub(started.elapsed());
                self.cable(&code, false, screen, left, false, None, Some(&attempt))
                    .and_then(|s| kept_unless_cancelled(s, &attempt))
                    .ok()
                    .map(|s| (code, s))
            }
            _ => None,
        };
        if let Some((code, session)) = better {
            self.connected(&code, &session);
            return Some(session);
        }
        // Don't let a caller's loop spin when attempts fail at once.
        attempt.pause(wait.saturating_sub(started.elapsed()));
        None
    }
}

impl Client {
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
            turn: AtomicUsize::new(0),
            cable_turn: CableTurn::new(),
            cable_paused: AtomicBool::new(false),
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

    fn identity_for_transport(&self) -> Identity {
        let id = self.identity();
        Identity::from_der(id.cert_der, id.key_der)
    }

    /// The network and the USB cable at once; the first to connect is
    /// used (the handshake, and pairing, happen only on that one).
    /// `take_over`: see [`Session::establish`]. `stop` ends it early.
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
        let runtime = crate::new_runtime()?;
        let identity = self.identity_for_transport();
        let (keep, connection) = runtime.block_on(async {
            let network = crate::dial_network(&offer, identity.clone());
            let cable = listen_cable(cable, &identity, offer.fingerprint, wait);
            unless_stopped(stop, Box::pin(first_ok(network, cable))).await
        })?;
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

    /// The USB cable only. Fails at once, without starting a runtime, when
    /// there is no cable link. Stops listening when `taps` sees a tap, or
    /// `stop` is cancelled. The caller holds the cable ([`CableTurn`]).
    #[allow(clippy::too_many_arguments)]
    fn cable(
        &self,
        code: &str,
        pair: bool,
        screen: ClientScreen,
        wait: Duration,
        take_over: bool,
        taps: Option<tokio::sync::watch::Receiver<u64>>,
        stop: Option<&Attempt>,
    ) -> Result<Arc<Session>, InkbridgeError> {
        let offer = PairingOffer::parse(code).map_err(|e| InkbridgeError::invalid_code(&e))?;
        let cable = self.cable_link().ok_or_else(InkbridgeError::no_cable)?;
        let runtime = crate::new_runtime()?;
        let identity = self.identity_for_transport();
        let (keep, connection) = runtime.block_on(unless_stopped(stop, async {
            tokio::select! {
                listened = listen_cable(Some(cable), &identity, offer.fingerprint, wait) => listened,
                () = tapped(taps) => Err(InkbridgeError::no_cable()),
            }
        }))?;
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

/// Waits for the computer on the USB link ([`Client::cable_link`]).
async fn listen_cable(
    cable: Option<Cable>,
    identity: &Identity,
    host: Fingerprint,
    wait: Duration,
) -> Result<(KeepAlive, Connection), InkbridgeError> {
    match cable {
        Some(Cable::Usbmux) => crate::listen_usbmux(identity, host, wait).await,
        Some(Cable::Tether(ip)) => crate::listen_tether(identity, ip, host, wait).await,
        None => Err(InkbridgeError::no_cable()),
    }
}

use ib_transport::Connection;

/// The first of two attempts to succeed; if both fail, the first's error
/// (the network's, which says more).
async fn first_ok<T>(
    a: impl std::future::Future<Output = Result<T, InkbridgeError>>,
    b: impl std::future::Future<Output = Result<T, InkbridgeError>>,
) -> Result<T, InkbridgeError> {
    tokio::pin!(a, b);
    let (mut a_err, mut b_done) = (None, false);
    loop {
        tokio::select! {
            r = &mut a, if a_err.is_none() => match r {
                Ok(v) => return Ok(v),
                Err(e) if b_done => return Err(e),
                Err(e) => a_err = Some(e),
            },
            r = &mut b, if !b_done => {
                if let Ok(v) = r {
                    return Ok(v);
                }
                if let Some(first) = a_err.take() {
                    return Err(first);
                }
                b_done = true;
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
        assert_eq!(*answers.lock().unwrap(), [true, false]);

        let cancelled = Attempt::new();
        cancelled.cancel();
        assert!(matches!(
            client.reconnect(code, screen(), cancelled),
            Err(InkbridgeError::Cancelled(_))
        ));
        assert_eq!(*answers.lock().unwrap(), [true, false], "never dialled");
    }

    /// A computer that takes connections and never answers them (TCP
    /// accepted by the kernel, UDP read by nobody): connecting hangs until
    /// it times out. Keep the sockets for as long as it should hang.
    fn silent_code() -> (String, std::net::TcpListener, std::net::UdpSocket) {
        let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = tcp.local_addr().unwrap();
        let udp = std::net::UdpSocket::bind(addr).unwrap();
        let code = PairingOffer {
            addrs: vec![addr],
            fingerprint: Identity::generate().unwrap().fingerprint(),
            secret: PairingSecret::random(),
        }
        .to_uri();
        (code, tcp, udp)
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
}

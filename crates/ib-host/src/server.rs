//! Accept loop and per-tablet sessions.
//!
//! The host runs up to [`HostConfig::max_sessions`] sessions at once, one
//! per tablet (ADR-0014): one unless the user turned on "Several tablets
//! at once". Each session runs on a task of its own, with its own
//! connection, control loop, video pipeline, display choice and status
//! entry; the pen thread (with its
//! arbiter), the display model, the pairing store and the cable links are
//! shared. Which tablet gets a session is [`admission::admit`].

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::mpsc::Sender;
use std::task::Poll;

use ib_protocol::{
    Capabilities, ControlMessage, PenFeatures, PenState, Region, TransportKind, VideoChunk,
    VideoCodec,
};
use ib_session::{HostSettings, PairingStore, host_authenticate, host_hello};
use ib_transport::{Connection, HostEndpoint, Identity, PairingOffer, PairingSecret};
use tokio::sync::Mutex;
use tracing::Instrument;

use crate::clock::now_us;
use crate::displays::{Displays, Owner};
use crate::pen_thread::{Input, PenInput, PenWatch, SessionId};
use crate::touch::TouchMapping;
use crate::video::VideoPipeline;

mod admission;
use admission::{Admission, Newcomer, Refusal, SessionInfo, admit};

/// How long the cable links wait after reaching a tablet while no session
/// runs, so the accept loop starts its session before they look again and
/// the tablet isn't dialled twice.
const DIALED_SETTLE: std::time::Duration = std::time::Duration::from_secs(5);

/// How long a connected peer has to open its control stream and
/// authenticate (pair, or say hello as a paired tablet), and to answer
/// whether it takes over from another tablet in session. The tablet app
/// does all of this right after connecting; a peer that stays silent is
/// dropped.
const HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Connections authenticating at once. Peers authenticate while a session
/// runs; this bounds what connecting peers can hold.
const MAX_AUTHENTICATING: usize = 16;

/// Unpaired peers authenticating at once: one more is closed as busy, so
/// strangers can't take up the room paired tablets need.
const MAX_UNPAIRED_AUTHENTICATING: usize = 1;

/// Peers authenticating at once whose pairing wasn't known when they
/// connected (the pairing store was busy for a moment): bounded on their
/// own, so neither a stranger slips past the unpaired cap nor a paired
/// tablet is turned away for it.
const MAX_UNKNOWN_AUTHENTICATING: usize = 2;

/// A place among the peers of one kind authenticating at once, given back
/// when the authentication's task ends in any way: done, panicked or
/// cancelled.
struct Slot(Arc<std::sync::atomic::AtomicUsize>);

impl Slot {
    /// A place in `taken`, unless `max` are taken already.
    fn take(taken: &Arc<std::sync::atomic::AtomicUsize>, max: usize) -> Option<Self> {
        let slot = Self(Arc::clone(taken));
        // Over the cap: the slot is given back as it drops.
        (taken.fetch_add(1, std::sync::atomic::Ordering::AcqRel) < max).then_some(slot)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// Encoded frames waiting for the network. Small on purpose: a deep queue is
/// latency; when it's full the pipeline skips to a keyframe instead.
const VIDEO_QUEUE: usize = 3;

/// Makes a capture source of a display (`None`: the main one), in place of
/// the OS's (tests). Fails as the OS's can (no screen-sharing permission).
pub type CaptureFactory = Arc<
    dyn Fn(Option<u64>) -> Result<Box<dyn ib_capture::ScreenSource>, ib_capture::CaptureError>
        + Send
        + Sync,
>;

/// An entry of the tablet's display menu that isn't a display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Offer {
    /// Become (or switch to) this kind of extra screen: sharp or filling.
    Kind(bool),
    /// Show the extra screen at this size step.
    Size(usize),
}

/// What an entry of the display menu sent to a tablet stands for.
#[derive(Debug, Clone)]
enum Listed {
    Display(ib_capture::Display),
    Offer(Offer),
}

/// A tablet that has authenticated, before its session starts.
#[derive(Debug)]
struct Admitted {
    conn: Connection,
    ctl: ib_transport::Control,
    hello: ib_protocol::ClientHello,
    /// It paired with the code on screen in this connection.
    newly_paired: bool,
    /// Its user asked for this connection, so it takes the computer over
    /// from another tablet in session.
    take_over: bool,
    /// It was asked whether it takes over (protocol 0.6).
    asked: bool,
    /// The tablet named to it in that question, which it takes over if
    /// its user agrees.
    named: Option<ib_transport::Fingerprint>,
    /// When its time to authenticate and answer runs out.
    deadline: tokio::time::Instant,
}

impl Admitted {
    /// What admission needs to know of it.
    fn newcomer(&self) -> Newcomer {
        Newcomer {
            fingerprint: self.conn.peer_fingerprint(),
            explicit: self.take_over,
            can_ask: !self.asked && self.hello.version.minor >= ib_protocol::TAKE_OVER_MINOR,
            named: self.named,
        }
    }
}

/// Why the host ends a running session.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Stop {
    /// Another tablet, with this name, took the computer over.
    TakenOver(String),
    /// The same tablet connected again.
    Replaced,
}

/// What the rest of the host tells a running session.
#[derive(Debug)]
enum Command {
    /// End the session, for this reason.
    Stop(Stop),
    /// Another session changed the displays (it took the extra screen, for
    /// one) or ended: move to the main display if this one's display was
    /// taken or is gone, try the picture again if there is none, and send
    /// the menu again if it changed.
    DisplaysChanged,
    /// The pen thread's arbiter gave the computer's pen to another tablet
    /// (`true`), or this one has it again or it is free (`false`): tell the
    /// tablet (protocol 0.7 `PenElsewhere`), so it hides its local ink.
    PenElsewhere(bool),
}

/// When a session's pen last touched its screen, for the rule "the pen used
/// longest ago goes" ([`admission::admit`], and the extra screen taken when
/// every one is in use, [`crate::displays`]). The session's datagram task
/// writes it, one store per batch that touches.
#[derive(Debug)]
struct PenUse {
    epoch: std::time::Instant,
    /// Milliseconds after `epoch`, plus one; 0: not yet.
    at: std::sync::atomic::AtomicU64,
}

impl PenUse {
    fn new(epoch: std::time::Instant) -> Self {
        Self {
            epoch,
            at: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// The pen touches the screen now.
    fn touched(&self) {
        let ms = u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX - 1);
        self.at.store(ms + 1, std::sync::atomic::Ordering::Relaxed);
    }

    /// When it last touched, `None` if not yet.
    fn last(&self) -> Option<std::time::Instant> {
        match self.at.load(std::sync::atomic::Ordering::Relaxed) {
            0 => None,
            ms => Some(self.epoch + std::time::Duration::from_millis(ms - 1)),
        }
    }
}

/// A tablet in session, as the host's session map keeps it (for the
/// authentication of other connections, the cable links and the status).
#[derive(Debug, Clone)]
struct Entry {
    name: String,
    /// Where its connection comes from.
    remote: IpAddr,
    /// When its session started.
    started: std::time::Instant,
    /// Its session as the pen thread knows it.
    pen: SessionId,
    last_pen: Arc<PenUse>,
    /// Its connection: its round trip, and closing it when the host stops.
    conn: Connection,
    commands: tokio::sync::mpsc::UnboundedSender<Command>,
    /// What the status shows of it, once the session started.
    status: Option<TabletStatus>,
}

impl Entry {
    fn info(&self, fingerprint: ib_transport::Fingerprint) -> SessionInfo {
        SessionInfo {
            fingerprint,
            started: self.started,
            last_pen: self.last_pen.last(),
        }
    }
}

/// What runs when a tablet has paired (see [`Host::run`]).
type OnPaired = Arc<dyn Fn(&str) + Send + Sync>;

/// A session the accept loop started: a task of its own, so what one
/// session waits for (an extra screen appearing, capture starting or
/// stopping) never holds up the others or the accept loop. Aborted if the
/// accept loop goes away (the host stops).
struct Running {
    task: tokio::task::JoinHandle<()>,
    fingerprint: ib_transport::Fingerprint,
    /// When it started.
    started: std::time::Instant,
    last_pen: Arc<PenUse>,
    conn: Connection,
    /// Tells the session to end; kept until it has.
    commands: tokio::sync::mpsc::UnboundedSender<Command>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Running {
    fn info(&self) -> SessionInfo {
        SessionInfo {
            fingerprint: self.fingerprint,
            started: self.started,
            last_pen: self.last_pen.last(),
        }
    }
}

/// What the accept loop waits for.
enum Event {
    /// The running session at this place ended.
    Ended(usize),
    /// A tablet connected (`dialled`: no) or was dialled on a cable.
    Connected { conn: Connection, dialled: bool },
    /// An authentication (or the answer to `InUse`, or a rejection)
    /// finished: the tablet to place.
    /// Boxed: an admitted tablet is large, the other events are small.
    Done(Box<anyhow::Result<Option<Admitted>>>),
    /// The endpoint closed.
    Closed,
}

/// Per-session resources, released when the session ends.
#[derive(Debug)]
struct SessionState {
    /// The tablet, as the display model knows it.
    owner: Owner,
    /// Whether it reported where it listens: once per session, more would
    /// only rewrite the file (ADR-0017, security).
    addresses_heard: bool,
    /// The session, as the pen thread knows it.
    pen: SessionId,
    /// Bounds of the display it shows.
    display: Region,
    /// The display it shows, if not the main one (for capture).
    capture_on: Option<u64>,
    video: Option<VideoPipeline>,
    /// Where encoded frames go and the tablet's decoder limit, to start
    /// the pipeline again on another display. `None` without video.
    video_out: Option<(tokio::sync::mpsc::Sender<VideoChunk>, (u32, u32))>,
    /// Aspect (width / height) of the tablet's drawing area.
    aspect: f64,
    /// The tablet's drawing area in its pixels.
    viewport: (u32, u32),
    /// Whether the tablet's app understands the display list (protocol 0.2).
    display_choice: bool,
    /// The largest picture the tablet's decoder takes.
    client_max: (u32, u32),
    /// The display menu last sent to the tablet: its `SelectDisplay`
    /// index points into this, whatever changed since.
    sent: Vec<(ib_protocol::DisplayInfo, Listed)>,
    /// The protocol minor version of the tablet's app.
    minor: u16,
    /// Whether touch was last set up for a session with a picture (see
    /// [`Host::set_up_touch`]).
    touch_video: bool,
    /// Its pen use, which holds its picture to a lower frame rate while
    /// it rests and another tablet's pen is in use ([`crate::idle`]).
    activity: Arc<crate::idle::TabletActivity>,
    /// Its video pipelines report their encoder here (tablets of protocol
    /// 0.9 or later), and the control loop tells the tablet.
    encoders: tokio::sync::mpsc::UnboundedSender<ib_encode::EncoderInfo>,
    encoder_news: tokio::sync::mpsc::UnboundedReceiver<ib_encode::EncoderInfo>,
    /// The encoder the tablet was last told of: a new picture on the same
    /// encoder (another display) is not reported again.
    told_encoder: Option<ib_encode::EncoderInfo>,
}

/// Logs what the network did to the video every couple of seconds (debug
/// level): how long frames waited to be handed to QUIC, and its loss and
/// window counters. A long wait means the link, not the encoder, stalled.
struct LinkLog {
    since: std::time::Instant,
    last: ib_transport::LinkStats,
    frames: u32,
    slowest: std::time::Duration,
}

impl LinkLog {
    const EVERY: std::time::Duration = std::time::Duration::from_secs(2);

    fn new(conn: &Connection) -> Self {
        Self {
            since: std::time::Instant::now(),
            last: conn.link_stats(),
            frames: 0,
            slowest: std::time::Duration::ZERO,
        }
    }

    fn sent(&mut self, conn: &Connection, wait: std::time::Duration) {
        self.frames += 1;
        self.slowest = self.slowest.max(wait);
        if self.since.elapsed() < Self::EVERY {
            return;
        }
        let now = conn.link_stats();
        tracing::debug!(
            frames = self.frames,
            slowest_send_ms = self.slowest.as_millis(),
            packets = now.sent_packets - self.last.sent_packets,
            lost = now.lost_packets - self.last.lost_packets,
            slowdowns = now.congestion_events - self.last.congestion_events,
            window_kb = now.window_bytes / 1024,
            rtt_ms = now.rtt.as_millis(),
            "video link"
        );
        *self = Self::new(conn);
        self.last = now;
    }
}

/// Whether an authentication failed because the tablet closed the
/// connection on purpose (QUIC) or ended or reset it (TCP). A tablet that
/// races the network and its cable closes the network connection it held
/// when the cable wins (`ib-ffi`'s `prefer_cable`), before it says hello.
fn closed_by_tablet(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| {
        let transport = cause
            .downcast_ref::<ib_transport::TransportError>()
            .or_else(|| match cause.downcast_ref::<ib_session::SessionError>() {
                Some(ib_session::SessionError::Transport(t)) => Some(t),
                _ => None,
            });
        transport.is_some_and(|t| {
            use std::io::ErrorKind::{ConnectionAborted, ConnectionReset, UnexpectedEof};
            t.closed_by_peer()
                || matches!(t, ib_transport::TransportError::Io(io)
                    if matches!(io.kind(), UnexpectedEof | ConnectionReset | ConnectionAborted))
        })
    })
}

/// A tablet that tries QUIC and TCP at once closes the one that loses the
/// race: normal, so not a warning. Other failures are.
fn log_failed_attempt(e: &ib_transport::TransportError) {
    if e.closed_by_peer() {
        tracing::debug!("connection attempt closed by the tablet: {e}");
    } else {
        tracing::warn!("connection attempt failed: {e}");
    }
}

#[derive(Debug, Clone)]
pub struct HostConfig {
    pub host_name: String,
    pub bind: SocketAddr,
    pub region: Region,
    pub pen_features: PenFeatures,
    /// Whether the pen backend can type (keyboard from the tablet).
    pub keyboard: bool,
    /// Whether the pen backend injects real touch (two-finger gestures go
    /// through as touch rather than as scrolling).
    pub touch: bool,
    /// Whether screen streaming is available on this host.
    pub video: bool,
    /// Tablets in session at once (at least one): one, where a tablet
    /// takes the computer over from the other (ADR-0013), unless "Several
    /// tablets at once" is on (ADR-0014).
    pub max_sessions: usize,
}

/// How long a pairing code works after it is shown: long enough to find
/// the tablet and scan, short enough that a photo of the screen is useless
/// later.
pub const PAIRING_VALID: std::time::Duration = std::time::Duration::from_mins(5);

/// Dials of a typed tablet code ([`Host::dial_tablet_code`]), and how long
/// each may take.
const TABLET_CODE_TRIES: usize = 3;
const TABLET_CODE_DIAL: std::time::Duration = std::time::Duration::from_secs(4);

/// What the host is doing, for a user interface (the tray app).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostStatus {
    /// The tablets in session, in the order their sessions started.
    pub tablets: Vec<TabletStatus>,
    /// Whether a pairing code is open (shown and not yet used or expired).
    pub pairing_open: bool,
    /// What keeps the host from working fully, with fixes; one of each
    /// kind, in the order of [`crate::ProblemKind`].
    pub problems: Vec<crate::HostProblem>,
}

impl HostStatus {
    /// The tablet whose session started first, if any is connected.
    pub fn tablet(&self) -> Option<&TabletStatus> {
        self.tablets.first()
    }
}

/// A connected tablet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabletStatus {
    pub name: String,
    /// Tells it apart from another tablet of the same name.
    pub fingerprint: ib_transport::Fingerprint,
    /// Over the USB cable (tethering or adb), rather than Wi-Fi.
    pub usb: bool,
    /// On the TCP fallback rather than QUIC.
    pub tcp: bool,
    /// The display it shows, by name; `None` until the host moves it off
    /// the one it started on (the main display, or the configured region).
    pub display: Option<String>,
    /// Whether its keyboard reaches this computer: the host can type here
    /// and the tablet's app sends keys.
    pub keyboard: bool,
}

/// A running host: endpoint, paired devices and the current pairing secret.
pub struct Host {
    /// Published status; see [`Host::status`].
    status: tokio::sync::watch::Sender<HostStatus>,
    /// The problems in that status.
    problems: crate::Problems,
    endpoint: HostEndpoint,
    identity: Identity,
    config: HostConfig,
    store: Mutex<PairingStore>,
    /// Secret shown in the current QR code and when it was made; `None` =
    /// pairing closed.
    pairing: Mutex<Option<(PairingSecret, std::time::Instant)>>,
    pen: Sender<PenInput>,
    /// The last session id given to the pen thread; each session gets the
    /// next.
    pen_session: std::sync::atomic::AtomicU64,
    /// The pen use of the sessions, to tell idle tablets
    /// ([`crate::idle`]).
    pen_activity: Arc<crate::idle::PenActivity>,
    /// The tablets in session, by fingerprint.
    sessions: std::sync::Mutex<HashMap<ib_transport::Fingerprint, Entry>>,
    /// Capture in place of the OS's (tests).
    capture: std::sync::OnceLock<CaptureFactory>,
    /// The display model in place of this computer's (tests).
    displays: std::sync::OnceLock<&'static Displays>,
    /// What brings tablets on a cable here (tethering, usbmuxd, adb).
    links: std::sync::Mutex<Vec<Arc<dyn crate::links::CableLink>>>,
    /// Tablets reached by dialling over USB, handed to the accept loop,
    /// which runs their session (or moves the running one onto the cable).
    dialed_tx: tokio::sync::mpsc::Sender<Connection>,
    /// Wakes the links loop for a look now ([`Host::hurry_links`]).
    hurry: tokio::sync::Notify,
    dialed_rx: Mutex<tokio::sync::mpsc::Receiver<Connection>>,
}

impl std::fmt::Debug for Host {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Host")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl Host {
    pub fn new(
        identity: Identity,
        config: HostConfig,
        store: PairingStore,
        pen: Sender<PenInput>,
    ) -> anyhow::Result<Arc<Self>> {
        Self::with_problems(identity, config, store, pen, crate::Problems::default())
    }

    /// Like [`new`](Self::new), publishing its status through `problems`
    /// (shared with the pen thread and the rest of the service).
    pub fn with_problems(
        identity: Identity,
        config: HostConfig,
        store: PairingStore,
        pen: Sender<PenInput>,
        problems: crate::Problems,
    ) -> anyhow::Result<Arc<Self>> {
        let endpoint = match HostEndpoint::bind(&identity, config.bind) {
            // The preferred port can be reserved by other software (e.g. WSL's
            // mirrored networking reserves a block of Windows ports). Any port
            // works because the QR code carries the actual one.
            Err(ib_transport::TransportError::Io(e))
                if e.kind() == std::io::ErrorKind::AddrInUse && config.bind.port() != 0 =>
            {
                tracing::warn!(
                    port = config.bind.port(),
                    "port unavailable, using a free one"
                );
                HostEndpoint::bind(&identity, SocketAddr::new(config.bind.ip(), 0))?
            }
            other => other?,
        };
        let (dialed_tx, dialed_rx) = tokio::sync::mpsc::channel(1);
        Ok(Arc::new(Self {
            status: problems.status().clone(),
            problems,
            endpoint,
            identity,
            config,
            store: Mutex::new(store),
            pairing: Mutex::new(None),
            sessions: std::sync::Mutex::new(HashMap::new()),
            capture: std::sync::OnceLock::new(),
            displays: std::sync::OnceLock::new(),
            links: std::sync::Mutex::new(Vec::new()),
            dialed_tx,
            dialed_rx: Mutex::new(dialed_rx),
            hurry: tokio::sync::Notify::new(),
            pen,
            pen_session: std::sync::atomic::AtomicU64::new(0),
            pen_activity: Arc::default(),
        }))
    }

    pub fn local_addr(&self) -> anyhow::Result<SocketAddr> {
        Ok(self.endpoint.local_addr()?)
    }

    /// The TCP fallback's address, if it listens.
    pub fn tcp_addr(&self) -> Option<SocketAddr> {
        self.endpoint.tcp_addr()
    }

    /// Tablets in session at once.
    fn max_sessions(&self) -> usize {
        self.config.max_sessions.max(1)
    }

    /// Opens pairing with a fresh one-time secret and returns the QR offer.
    pub async fn open_pairing(&self) -> anyhow::Result<PairingOffer> {
        let secret = PairingSecret::random();
        *self.pairing.lock().await = Some((secret, std::time::Instant::now()));
        self.status.send_modify(|s| s.pairing_open = true);
        let port = self.local_addr()?.port();
        Ok(PairingOffer {
            addrs: advertised_addrs(port),
            fingerprint: self.identity.fingerprint(),
            secret,
        })
    }

    /// The secret of the code on screen, unless it has expired.
    async fn pairing_secret(&self) -> Option<PairingSecret> {
        let mut pairing = self.pairing.lock().await;
        if pairing.is_some_and(|(_, made)| made.elapsed() > PAIRING_VALID) {
            tracing::info!("the pairing code expired; run with --pair for a new one");
            *pairing = None;
            self.status.send_modify(|s| s.pairing_open = false);
        }
        pairing.map(|(secret, _)| secret)
    }

    fn sessions(&self) -> std::sync::MutexGuard<'_, HashMap<ib_transport::Fingerprint, Entry>> {
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The tablets in session, as admission sees them, with their names.
    fn in_session(&self) -> Vec<(SessionInfo, String)> {
        self.sessions()
            .iter()
            .map(|(fp, e)| (e.info(*fp), e.name.clone()))
            .collect()
    }

    /// The name of tablet `fingerprint` in session.
    fn name_of(&self, fingerprint: ib_transport::Fingerprint) -> String {
        self.sessions()
            .get(&fingerprint)
            .map_or_else(String::new, |e| e.name.clone())
    }

    /// Publishes the tablets in session whose session started.
    fn publish_tablets(&self) {
        let mut tablets: Vec<(std::time::Instant, TabletStatus)> = self
            .sessions()
            .values()
            .filter_map(|e| e.status.clone().map(|s| (e.started, s)))
            .collect();
        tablets.sort_by_key(|(started, _)| *started);
        let tablets: Vec<TabletStatus> = tablets.into_iter().map(|(_, t)| t).collect();
        self.status.send_if_modified(|s| {
            let changed = s.tablets != tablets;
            s.tablets = tablets;
            changed
        });
    }

    /// A session started: the status shows its tablet.
    fn publish_tablet(
        &self,
        session: &SessionState,
        conn: &Connection,
        name: &str,
        transport: TransportKind,
    ) {
        if let Some(entry) = self
            .sessions()
            .get_mut(&session.owner)
            .filter(|e| e.pen == session.pen)
        {
            let display = entry.status.take().and_then(|s| s.display);
            entry.status = Some(TabletStatus {
                name: name.to_owned(),
                fingerprint: session.owner,
                usb: transport == TransportKind::Usb,
                tcp: conn.is_tcp(),
                display,
                keyboard: self.config.keyboard && session.minor >= ib_protocol::KEYBOARD_MINOR,
            });
        }
        self.publish_tablets();
    }

    /// Session `pen` of tablet `owner` is over: it leaves the session map
    /// and the status, and the other sessions look again at what they
    /// show (one without a picture tries again). Its problems go too (the
    /// other sessions' stay): the next session tries capture and the
    /// encoder again.
    fn session_over(&self, owner: Owner, pen: SessionId) {
        {
            let mut sessions = self.sessions();
            if sessions.get(&owner).is_some_and(|e| e.pen == pen) {
                sessions.remove(&owner);
            }
        }
        self.displays_changed(owner);
        self.publish_tablets();
        self.problems.for_session(pen).session_ended();
    }

    /// Follows the host's status (tablets connected, pairing open, problems).
    pub fn status(&self) -> tokio::sync::watch::Receiver<HostStatus> {
        self.status.subscribe()
    }

    /// Raises and clears the problems in the status.
    pub fn problems(&self) -> &crate::Problems {
        &self.problems
    }

    /// Round trip to tablet `fingerprint`, while it is in session.
    pub fn tablet_rtt(
        &self,
        fingerprint: ib_transport::Fingerprint,
    ) -> Option<std::time::Duration> {
        self.sessions().get(&fingerprint).map(|e| e.conn.rtt())
    }

    /// Captures through `factory` instead of the OS (tests); once.
    pub fn use_capture(&self, factory: CaptureFactory) {
        let _ = self.capture.set(factory);
    }

    /// A tablet counts as idle after `after` instead of
    /// [`crate::idle::IDLE_AFTER`] (tests).
    #[cfg(test)]
    fn set_idle_after(&self, after: std::time::Duration) {
        self.pen_activity.set_idle_after(after);
    }

    /// Uses `displays` instead of this computer's display model (tests);
    /// once, before the host runs.
    #[cfg(test)]
    fn use_displays(&self, displays: &'static Displays) {
        let _ = self.displays.set(displays);
    }

    /// The display model the sessions share: this computer's
    /// ([`Displays::get`]).
    fn displays(&self) -> &'static Displays {
        self.displays.get().copied().unwrap_or_else(Displays::get)
    }

    /// Stops accepting tablets: the endpoint closes, and its port is free
    /// once the tasks still holding the host have ended.
    pub fn close_endpoint(&self) {
        self.endpoint.close();
    }

    /// Ends every tablet's session (the host is stopping), so the tablets
    /// hear of it at once instead of after their idle timeout.
    pub fn end_session(&self) {
        let ended: Vec<Entry> = self.sessions().drain().map(|(_, e)| e).collect();
        for entry in ended {
            entry.conn.close("the computer stopped Inkbridge");
        }
        self.status.send_modify(|s| s.tablets.clear());
    }

    /// Closes pairing (the code on screen stops working).
    pub async fn close_pairing(&self) {
        *self.pairing.lock().await = None;
        self.status.send_modify(|s| s.pairing_open = false);
    }

    /// Dials the tablet whose code its user typed here (ADR-0017): the
    /// tablet couldn't reach this computer, and listens at that address
    /// while it waits. While pairing is open any tablet may answer (the
    /// session then needs the pairing secret, as for a tablet that
    /// connects here); otherwise only a paired one. The session runs as
    /// any other.
    pub async fn dial_tablet_code(&self, typed: &str) -> anyhow::Result<()> {
        let addr = SocketAddr::V4(ib_protocol::tablet_code::parse(typed)?);
        self.dial_tablet_at(addr).await
    }

    /// [`Self::dial_tablet_code`] at an address already checked (tests dial
    /// loopback, which no code may name).
    async fn dial_tablet_at(&self, addr: SocketAddr) -> anyhow::Result<()> {
        let pairing = self.pairing_secret().await.is_some();
        let paired: Vec<ib_transport::Fingerprint> = self
            .store
            .lock()
            .await
            .devices()
            .iter()
            .map(|d| d.fingerprint)
            .collect();
        if !pairing && paired.is_empty() {
            anyhow::bail!(
                "pairing isn't open: show the pairing code first (inkbridge-host --pair)"
            );
        }
        tracing::info!(%addr, pairing, "dialling the tablet whose code was typed");
        let mut last = None;
        // QUIC resends its first packet by itself; a few tries cover a
        // tablet that is a moment late to listen.
        for _ in 0..TABLET_CODE_TRIES {
            let dial = async {
                if pairing {
                    self.endpoint.dial_unpaired(addr).await
                } else {
                    self.endpoint.dial(addr, paired.clone()).await
                }
            };
            match tokio::time::timeout(TABLET_CODE_DIAL, dial).await {
                Ok(Ok(conn)) => {
                    self.dialed_tx
                        .send(conn)
                        .await
                        .map_err(|_| anyhow::anyhow!("the host is stopping"))?;
                    return Ok(());
                }
                Ok(Err(e)) => last = Some(anyhow::Error::from(e)),
                Err(_) => last = Some(anyhow::anyhow!("no answer")),
            }
        }
        Err(last.unwrap_or_else(|| anyhow::anyhow!("no answer")).context(format!(
            "the tablet at {addr} didn't answer: check the code, and that the tablet still shows it"
        )))
    }

    /// Where a tablet in session says it listens while it connects
    /// ([`crate::links::NetworkLink`] dials it there).
    /// Once per session, see [`SessionState::addresses_heard`].
    async fn remember_addresses(&self, session: &mut SessionState, addrs: &[SocketAddr]) {
        if std::mem::replace(&mut session.addresses_heard, true) {
            tracing::debug!(?addrs, "the tablet reported its addresses again; ignored");
            return;
        }
        tracing::debug!(?addrs, "the tablet listens here while it connects");
        if let Err(e) = self.store.lock().await.set_addresses(session.owner, addrs) {
            tracing::warn!("couldn't save the tablet's addresses: {e}");
        }
    }

    /// The paired tablets.
    pub async fn paired_devices(&self) -> Vec<ib_session::PairedDevice> {
        self.store.lock().await.devices().to_vec()
    }

    /// Unpairs a tablet; it needs a pairing code to connect again.
    pub async fn forget(&self, fingerprint: ib_transport::Fingerprint) -> anyhow::Result<()> {
        Ok(self.store.lock().await.remove(fingerprint)?)
    }

    pub async fn paired_count(&self) -> usize {
        self.store.lock().await.devices().len()
    }

    /// Serves tablets until the endpoint closes: tablets connecting over
    /// Wi-Fi, and tablets on a cable, which this host dials. `on_paired`
    /// runs when a tablet has paired, e.g. to show a new QR code.
    pub async fn run(self: Arc<Self>, on_paired: impl Fn(&str) + Send + Sync + 'static) {
        // An extra screen per tablet in session, as many as the OS can make.
        self.displays().set_session_limit(self.max_sessions());
        let on_paired: OnPaired = Arc::new(on_paired);
        tokio::join!(self.accept_loop(&on_paired), self.links_loop());
    }

    /// Sends session `pen`'s `input` to the pen thread.
    fn to_pen(&self, pen: SessionId, input: Input) {
        let _ = self.pen.send(PenInput::Session(pen, input));
    }

    /// Takes in connections and runs their sessions. Each new connection
    /// authenticates on a task of its own, while sessions run, and is then
    /// placed: it starts a session beside the others while there is room,
    /// replaces its own tablet's session, takes a session over if its user
    /// asked for it, and is turned away as busy otherwise (the rule is
    /// [`admission::admit`]).
    async fn accept_loop(self: &Arc<Self>, on_paired: &OnPaired) {
        // One accept is kept across sessions: dropping it part-way would
        // drop the tablet whose handshake it is carrying.
        let mut accept = Box::pin(self.endpoint.accept());
        let mut dialed = self.dialed_rx.lock().await;
        let mut sessions: Vec<Running> = Vec::new();
        let mut authenticating = tokio::task::JoinSet::new();
        let unpaired = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let unknown = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        loop {
            let event = tokio::select! {
                i = Self::any_ended(&mut sessions) => Event::Ended(i),
                incoming = accept.as_mut() => match incoming {
                    None => Event::Closed,
                    Some(incoming) => {
                        accept.set(self.endpoint.accept());
                        match incoming {
                            Ok(conn) => Event::Connected { conn, dialled: false },
                            Err(e) => {
                                log_failed_attempt(&e);
                                continue;
                            }
                        }
                    }
                },
                Some(conn) = dialed.recv() => Event::Connected { conn, dialled: true },
                Some(done) = authenticating.join_next(), if !authenticating.is_empty() => {
                    match done {
                        Ok(result) => Event::Done(Box::new(result)),
                        Err(e) => {
                            tracing::warn!("authentication task failed: {e}");
                            continue;
                        }
                    }
                }
            };
            match event {
                Event::Ended(i) => {
                    sessions.swap_remove(i);
                }
                Event::Closed => {
                    for mut running in sessions.drain(..) {
                        let _ = (&mut running.task).await;
                    }
                    return;
                }
                Event::Connected { conn, dialled } => {
                    let peer = conn.peer_fingerprint();
                    // Not waiting for the store: placing the tablets that
                    // authenticated would stall meanwhile. While it is busy (a
                    // tablet being saved), the peer's pairing is unknown
                    // and has a small cap of its own.
                    let paired = self.store.try_lock().ok().map(|s| s.is_paired(peer));
                    if paired == Some(true) && !dialled && !over_usb(&conn) {
                        self.hurry_links();
                    }
                    let slot = match paired {
                        _ if authenticating.len() >= MAX_AUTHENTICATING => None,
                        Some(true) => Some(None),
                        Some(false) => Slot::take(&unpaired, MAX_UNPAIRED_AUTHENTICATING).map(Some),
                        None => Slot::take(&unknown, MAX_UNKNOWN_AUTHENTICATING).map(Some),
                    };
                    let Some(slot) = slot else {
                        tracing::debug!(peer = %conn.remote_addr(), ?paired, "busy: too many connections authenticating");
                        conn.close("busy");
                        continue;
                    };
                    let host = Arc::clone(self);
                    authenticating.spawn(async move {
                        let _slot = slot;
                        host.authenticate(conn).await
                    });
                }
                Event::Done(done) => match *done {
                    Ok(Some(admitted)) => {
                        self.place(admitted, &mut sessions, &mut authenticating, on_paired)
                            .await;
                    }
                    Ok(None) => {}
                    // A tablet that also reached this host on its cable
                    // closes the network connection it held: normal.
                    Err(e) if closed_by_tablet(&e) => {
                        tracing::debug!(
                            "connection closed by the tablet before its session: {e:#}"
                        );
                    }
                    Err(e) => tracing::warn!("connection not admitted: {e:#}"),
                },
            }
        }
    }

    /// Where among the running `sessions` one ended; never, if none runs.
    /// A session that ended must be removed before this is awaited again.
    async fn any_ended(sessions: &mut [Running]) -> usize {
        std::future::poll_fn(|cx| {
            for (i, running) in sessions.iter_mut().enumerate() {
                if let Poll::Ready(ended) = std::pin::Pin::new(&mut running.task).poll(cx) {
                    if let Err(e) = ended {
                        tracing::warn!("session task failed: {e}");
                    }
                    return Poll::Ready(i);
                }
            }
            Poll::Pending
        })
        .await
    }

    /// Starts the session of an authenticated tablet, or ends a running
    /// one first, or turns the tablet away (see [`Host::accept_loop`]).
    async fn place(
        self: &Arc<Self>,
        admitted: Admitted,
        sessions: &mut Vec<Running>,
        authenticating: &mut tokio::task::JoinSet<anyhow::Result<Option<Admitted>>>,
        on_paired: &OnPaired,
    ) {
        let peer = admitted.conn.peer_fingerprint();
        let name = admitted.hello.device_name.clone();
        // The sessions this loop runs, not the session map: a session
        // started here must never drop one that still runs.
        let running: Vec<SessionInfo> = sessions.iter().map(Running::info).collect();
        match admit(&running, &admitted.newcomer(), self.max_sessions()) {
            Admission::Start => {}
            Admission::Replace(old) => {
                let stop = if old == peer {
                    // The same tablet again, admitted: its old session is
                    // dead (app restarted, network changed) even if the
                    // idle timeout hasn't noticed yet, or it's now on the
                    // cable. Not sooner: a tablet that dials on two links
                    // drops the one the other beat, and that one must not
                    // end the session the winner started.
                    tracing::info!(tablet = %name, "the tablet reconnected, ending its previous session");
                    if let Some(running) = sessions.iter().find(|r| r.fingerprint == old) {
                        running.conn.close("replaced by a new connection");
                    }
                    Stop::Replaced
                } else {
                    let in_session = self.name_of(old);
                    tracing::info!(tablet = %name, from = %in_session, "the tablet takes the computer over");
                    Stop::TakenOver(name)
                };
                let place = sessions.iter().position(|r| r.fingerprint == old);
                if let Some(i) = place {
                    let mut ending = sessions.swap_remove(i);
                    let _ = ending.commands.send(Command::Stop(stop));
                    // The other sessions go on meanwhile.
                    loop {
                        tokio::select! {
                            _ = &mut ending.task => break,
                            i = Self::any_ended(sessions) => {
                                sessions.swap_remove(i);
                            }
                        }
                    }
                }
            }
            Admission::Refuse(Refusal::InUse(_)) => {
                // It authenticated before this session started: ask now.
                let host = Arc::clone(self);
                let deadline = admitted
                    .deadline
                    .max(tokio::time::Instant::now() + std::time::Duration::from_secs(1));
                authenticating.spawn(async move {
                    tokio::time::timeout_at(deadline, host.ask(admitted))
                        .await
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("no answer in time")))
                });
                return;
            }
            Admission::Refuse(Refusal::Busy) => {
                // Idle tablets on a cable are reached every few seconds:
                // not news.
                let in_session: Vec<String> =
                    self.in_session().into_iter().map(|(_, n)| n).collect();
                tracing::debug!(tablet = %name, ?in_session, "busy: an older app gets Busy");
                authenticating.spawn(async move {
                    let mut ctl = admitted.ctl;
                    let reject = ib_session::host_reject(&mut ctl, ib_protocol::RejectReason::Busy);
                    let _ = tokio::time::timeout(std::time::Duration::from_secs(1), reject).await;
                    admitted.conn.close("busy");
                    Ok(None)
                });
                return;
            }
        }
        sessions.push(self.start(admitted, on_paired));
    }

    /// Starts the session of `admitted` on a task of its own.
    fn start(self: &Arc<Self>, admitted: Admitted, on_paired: &OnPaired) -> Running {
        let conn = admitted.conn.clone();
        let fingerprint = conn.peer_fingerprint();
        let name = admitted.hello.device_name.clone();
        let started = std::time::Instant::now();
        // A session of its own for the pen thread.
        let pen = SessionId(
            self.pen_session
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                + 1,
        );
        let last_pen = Arc::new(PenUse::new(started));
        let (commands, commands_rx) = tokio::sync::mpsc::unbounded_channel();
        self.sessions().insert(
            fingerprint,
            Entry {
                name: name.clone(),
                remote: conn.remote_addr().ip().to_canonical(),
                started,
                pen,
                last_pen: Arc::clone(&last_pen),
                conn: conn.clone(),
                commands: commands.clone(),
                status: None,
            },
        );
        let tablets: Vec<Ipv4Addr> = crate::usb::tether_links()
            .iter()
            .map(|l| l.tablet)
            .collect();
        let kind = transport_of(conn.remote_addr().ip(), conn.is_tcp(), &tablets);
        let host = Arc::clone(self);
        let on_paired = Arc::clone(on_paired);
        let session_pen = Arc::clone(&last_pen);
        let session = async move {
            host.run_session(admitted, kind, pen, session_pen, &on_paired, commands_rx)
                .await;
        }
        .instrument(tracing::info_span!("session", tablet = %name));
        Running {
            task: tokio::spawn(session),
            fingerprint,
            started,
            last_pen,
            conn,
            commands,
        }
    }

    /// A paired tablet connected over the network. If it is on a cable
    /// too, it holds that connection unused for a moment and takes the
    /// cable if this host dials it there by then (`ib-ffi`'s
    /// `prefer_cable`): the links look at once, unpaced
    /// ([`crate::links::CableLink::hurry`]), rather than in up to
    /// [`crate::links::BUSY_REDIAL`].
    fn hurry_links(&self) {
        for link in self
            .links
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
        {
            link.hurry();
        }
        self.hurry.notify_one();
    }

    /// Adds a way to reach tablets on a cable (see [`crate::links`]).
    pub fn add_link(&self, link: Arc<dyn crate::links::CableLink>) {
        tracing::debug!(link = link.name(), "cable link");
        self.links
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(link);
    }

    /// Every second, asks each cable link to reach the tablets wanted
    /// there: any paired tablet while no session runs; while sessions run,
    /// the paired tablets not in session (they start one beside the others
    /// while there is room; when the host is full, one whose user asks for
    /// the computer takes a session over), and the tablets in session over
    /// the network, so plugging in the cable moves their session. The links
    /// pace their dialling while sessions run (see [`crate::links::Pace`]).
    async fn links_loop(&self) {
        loop {
            tokio::select! {
                () = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
                () = self.hurry.notified() => {}
            }
            let links: Vec<_> = self
                .links
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if links.is_empty() {
                continue;
            }
            let want = self.cable_want().await;
            // At once: a link waiting for an unanswered dial must not hold
            // up the cable's.
            futures_util::future::join_all(links.iter().map(|link| link.reach(&want, self))).await;
        }
    }

    async fn cable_want(&self) -> crate::links::Want {
        use crate::links::Want;
        let paired: Vec<ib_transport::Fingerprint> = self
            .store
            .lock()
            .await
            .devices()
            .iter()
            .map(|d| d.fingerprint)
            .collect();
        let sessions = self.sessions();
        if sessions.is_empty() {
            return Want::Any(paired);
        }
        Want::Busy {
            others: paired
                .into_iter()
                .filter(|fp| !sessions.contains_key(fp))
                .collect(),
            // Always wanted while on the network: the links can't tell
            // which tablet a cable leads to, so a dial to it must accept it
            // whenever the pace lets it out.
            upgrade: sessions
                .iter()
                .filter(|(_, e)| e.status.as_ref().is_some_and(|t| !t.usb))
                .map(|(fp, _)| *fp)
                .collect(),
            sessions: sessions.values().map(|e| e.remote).collect(),
        }
    }

    /// Runs one session and releases what it held: the pen, the extra
    /// display (after a grace period, unless the tablet comes back), the
    /// connection and the status entry. `pen` is the session as the pen
    /// thread knows it; `commands` tell it what happens around it.
    async fn run_session(
        &self,
        admitted: Admitted,
        transport: TransportKind,
        pen: SessionId,
        last_pen: Arc<PenUse>,
        on_paired: &OnPaired,
        mut commands: tokio::sync::mpsc::UnboundedReceiver<Command>,
    ) {
        let conn = admitted.conn.clone();
        let name = admitted.hello.device_name.clone();
        if admitted.newly_paired {
            on_paired(&name);
        }
        let protocol = if conn.is_tcp() { "TCP" } else { "QUIC" };
        tracing::info!(peer = %conn.remote_addr(), ?transport, protocol, "tablet connected");
        let owner = conn.peer_fingerprint();
        // Ends the session in the display model also when this task is
        // aborted (the host stops).
        let (shown, in_session) = self.displays().session_started(owner);
        let pen_use = Arc::clone(&last_pen);
        in_session.pen_used_by(Arc::new(move || pen_use.last()));
        if admitted.hello.version.minor >= ib_protocol::PEN_ELSEWHERE_MINOR {
            self.watch_pen(owner, pen);
        }
        let started = Started {
            transport,
            shown,
            pen,
            last_pen,
        };
        match self.serve(admitted, started, &mut commands).await {
            Ok(Some(Stop::TakenOver(by))) => {
                tracing::info!(tablet = %name, %by, "session taken over");
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("session ended: {e}"),
        }
        self.to_pen(pen, Input::Disconnected);
        drop(in_session);
        conn.close("session over");
        self.session_over(owner, pen);
        tracing::info!("tablet disconnected");
    }

    /// Authenticates a new connection within [`HANDSHAKE_TIMEOUT`]: waits
    /// for its control stream, pairs it or checks that it is paired, and
    /// asks whether it takes over if the host is full.
    /// `None` if it declined.
    async fn authenticate(self: Arc<Self>, conn: Connection) -> anyhow::Result<Option<Admitted>> {
        let deadline = tokio::time::Instant::now() + HANDSHAKE_TIMEOUT;
        tokio::time::timeout_at(deadline, async {
            let mut ctl = conn.accept_control().await?;
            let pending = self.pairing_secret().await;
            let peer = conn.peer_fingerprint();
            let host_name = &self.config.host_name;
            let (hello, newly_paired) =
                host_authenticate(&mut ctl, peer, host_name, &self.store, pending).await?;
            if newly_paired {
                // One-time secret: never accept it twice, not even from a
                // tablet that was paired before.
                self.close_pairing().await;
            }
            self.ask(Admitted {
                conn: conn.clone(),
                ctl,
                hello,
                // Pairing with the code on screen: its user asked.
                take_over: newly_paired,
                newly_paired,
                asked: false,
                named: None,
                deadline,
            })
            .await
        })
        .await
        .map_err(|_| anyhow::anyhow!("no handshake within {} s", HANDSHAKE_TIMEOUT.as_secs()))?
        .inspect_err(|_| conn.close("not admitted"))
    }

    /// If the host is full, asks a tablet of protocol 0.6 or later whether
    /// it takes over from the session whose pen was used longest ago; if
    /// it does, that session is the one it replaces. `None` if it declined; older apps can't be asked and are placed as
    /// they are.
    async fn ask(&self, mut admitted: Admitted) -> anyhow::Result<Option<Admitted>> {
        let in_session = self.in_session();
        let running: Vec<SessionInfo> = in_session.iter().map(|(s, _)| *s).collect();
        let admission = admit(&running, &admitted.newcomer(), self.max_sessions());
        let Admission::Refuse(Refusal::InUse(by)) = admission else {
            return Ok(Some(admitted));
        };
        let Some((_, other)) = in_session.into_iter().find(|(s, _)| s.fingerprint == by) else {
            return Ok(Some(admitted));
        };
        admitted.asked = true;
        admitted.named = Some(by);
        if ib_session::host_ask_take_over(&mut admitted.ctl, &other).await? {
            admitted.take_over = true;
            return Ok(Some(admitted));
        }
        // Idle tablets on a cable are reached every few seconds: not news.
        tracing::debug!(
            tablet = %admitted.hello.device_name,
            in_session = %other,
            "busy: the tablet didn't ask to take over"
        );
        admitted.conn.close("busy");
        Ok(None)
    }

    /// One session of an authenticated tablet, until it ends or a command
    /// stops it. Returns why the host stopped it, if it did.
    async fn serve(
        &self,
        admitted: Admitted,
        started: Started,
        commands: &mut tokio::sync::mpsc::UnboundedReceiver<Command>,
    ) -> anyhow::Result<Option<Stop>> {
        let Admitted {
            conn,
            mut ctl,
            hello,
            ..
        } = admitted;
        let Started {
            transport,
            shown,
            pen,
            last_pen,
        } = started;
        let conn = &conn;
        let display = shown.as_ref().map_or(self.config.region, |d| d.bounds);
        let settings = HostSettings {
            host_name: self.config.host_name.clone(),
            caps: Capabilities {
                video_codecs: if self.config.video {
                    vec![VideoCodec::H264]
                } else {
                    vec![]
                },
                max_width: display.width,
                max_height: display.height,
                max_fps: 60,
                pen: self.config.pen_features,
            },
            region: display,
            transport,
        };
        host_hello(&mut ctl, &hello, &settings).await?;
        tracing::info!(device = %hello.device_name, "session started");
        let (encoders, encoder_news) = tokio::sync::mpsc::unbounded_channel();
        let mut session = SessionState {
            owner: conn.peer_fingerprint(),
            addresses_heard: false,
            pen,
            display,
            capture_on: None,
            video: None,
            video_out: None,
            aspect: f64::from(hello.screen_width.max(1)) / f64::from(hello.screen_height.max(1)),
            viewport: (hello.screen_width, hello.screen_height),
            display_choice: hello.version.minor >= ib_protocol::DISPLAY_CHOICE_MINOR,
            client_max: (hello.caps.max_width, hello.caps.max_height),
            sent: Vec::new(),
            minor: hello.version.minor,
            touch_video: false,
            activity: Arc::new(self.pen_activity.join(crate::clock::now_us())),
            encoders,
            encoder_news,
            told_encoder: None,
        };
        self.publish_tablet(&session, conn, &hello.device_name, transport);
        // The pen thread learns where this tablet starts before an extra
        // screen is made again (under the same id, on Linux).
        if let Some(shown) = &shown {
            self.show(&mut session, shown);
        }
        if self.restore_extra_display(&mut session) {
            self.displays_changed(session.owner);
        }
        let region = self
            .apply_viewport(
                &mut ctl,
                pen,
                session.display,
                hello.screen_width,
                hello.screen_height,
            )
            .await?;

        // Video: only if both sides support it (codec negotiated).
        self.announce(&mut ctl, &mut session, hello.version.minor)
            .await?;
        let video_task = settings
            .caps
            .negotiate_codec(&hello.caps)
            .map(|_| self.start_video(conn, &mut session, region));

        self.set_up_touch(&mut ctl, &mut session).await?;

        let datagrams = self.forward_pen(conn, pen, last_pen, Arc::clone(&session.activity));
        let result = self.control_loop(&mut ctl, &mut session, commands).await;
        if let Ok(Some(why)) = &result {
            Self::tell_why(conn, &mut ctl, why, hello.version.minor).await;
        }
        datagrams.abort();
        // Its last batch reaches the pen thread before the session's end.
        let _ = datagrams.await;
        Self::stop_video(&mut session);
        drop(session);
        if let Some(t) = video_task {
            t.abort();
        }
        result
    }

    /// Hands the session's pen datagrams to the pen thread, on a task of
    /// their own. After each batch went, it notes when the pen touched
    /// (`last_pen`) and when it touched or hovered (`activity`).
    fn forward_pen(
        &self,
        conn: &Connection,
        pen: SessionId,
        last_pen: Arc<PenUse>,
        activity: Arc<crate::idle::TabletActivity>,
    ) -> tokio::task::JoinHandle<()> {
        let pen_rx = conn.pen();
        let pen_tx = self.pen.clone();
        tokio::spawn(async move {
            while let Ok(batch) = pen_rx.recv().await {
                let touches = batch.samples.iter().any(|s| s.state == PenState::Contact);
                let in_use = crate::idle::counts_as_use(&batch.samples);
                // The batch goes first: noting the touch can wait.
                if pen_tx
                    .send(PenInput::Session(pen, Input::Batch(batch)))
                    .is_err()
                {
                    break;
                }
                if in_use {
                    activity.used(crate::clock::now_us());
                }
                if touches {
                    last_pen.touched();
                }
            }
        })
    }

    /// Starts the session's picture of `region` and the task sending it.
    fn start_video(
        &self,
        conn: &Connection,
        session: &mut SessionState,
        region: Region,
    ) -> tokio::task::JoinHandle<Result<(), ib_transport::TransportError>> {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<VideoChunk>(VIDEO_QUEUE);
        let client_max = session.client_max;
        session.video_out = Some((tx, client_max));
        // Without a picture now (capture failed) the stream still opens:
        // the picture starts when capture works again, or when the tablet
        // chooses another display.
        self.restart_video(session, region);
        let conn = conn.clone();
        tokio::spawn(async move {
            let mut stream = conn.open_video().await?;
            let mut link = LinkLog::new(&conn);
            while let Some(chunk) = rx.recv().await {
                let started = std::time::Instant::now();
                stream.send(&chunk).await?;
                link.sent(&conn, started.elapsed());
            }
            Ok(())
        })
    }

    /// Starts the session's picture of `region` on the display it shows,
    /// if it has video. A problem of the session's is raised when the
    /// screen can't be captured.
    fn restart_video(&self, session: &mut SessionState, region: Region) {
        Self::stop_video(session);
        let Some((out, client_max)) = &session.video_out else {
            return;
        };
        let problems = self.problems.for_session(session.pen);
        // Opening capture can take a while (macOS asks the system for the
        // display's stream).
        let pipeline = blocking(|| match self.capture.get() {
            Some(make) => make(session.capture_on)
                .map_err(anyhow::Error::from)
                .and_then(|source| {
                    VideoPipeline::start_with(
                        source,
                        None,
                        region,
                        *client_max,
                        out.clone(),
                        &problems,
                    )
                }),
            None => VideoPipeline::start(
                session.capture_on,
                region,
                *client_max,
                out.clone(),
                &problems,
            ),
        });
        match pipeline {
            Ok(p) => {
                p.pace_by(Arc::clone(&session.activity));
                if session.minor >= ib_protocol::ENCODER_MINOR {
                    p.report_encoders(session.encoders.clone());
                }
                session.video = Some(p);
            }
            Err(e) => {
                tracing::warn!("screen streaming unavailable: {e:#}");
                problems.capture_failed(&e);
            }
        }
    }

    /// Stops the session's picture, if it has one: waits for its capture
    /// and encoder to stop.
    fn stop_video(session: &mut SessionState) {
        if let Some(video) = session.video.take() {
            blocking(|| drop(video));
        }
    }

    /// Tells a tablet of protocol 0.6 or later that another tablet took
    /// the computer over, and waits for it to close the connection: closing
    /// it here could drop the message before the app has read it. Older
    /// apps just see the session end. Bounded: a tablet that doesn't read
    /// must not hold up the one taking over.
    async fn tell_why(conn: &Connection, ctl: &mut ib_transport::Control, why: &Stop, minor: u16) {
        let Stop::TakenOver(by) = why else { return };
        if minor < ib_protocol::TAKE_OVER_MINOR {
            return;
        }
        let told = async {
            ctl.send(&ControlMessage::TakenOver { by: by.clone() })
                .await?;
            ctl.close_send().await;
            conn.closed().await;
            Ok::<_, ib_transport::TransportError>(())
        };
        match tokio::time::timeout(std::time::Duration::from_secs(1), told).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::debug!("could not tell the tablet it was taken over: {e}"),
            Err(_) => tracing::debug!("the tablet didn't take the news of the take-over in time"),
        }
    }

    /// The tablet's display menu: the displays it can choose from, then the
    /// offers to become an extra screen (without a size: those displays
    /// don't exist yet).
    fn display_menu(&self, session: &SessionState) -> Vec<(ib_protocol::DisplayInfo, Listed)> {
        let mut menu: Vec<(ib_protocol::DisplayInfo, Listed)> = self
            .displays()
            .for_tablet(session.owner)
            .into_iter()
            .map(|d| {
                let info = ib_protocol::DisplayInfo {
                    name: d.name.clone(),
                    bounds: d.bounds,
                };
                (info, Listed::Display(d))
            })
            .collect();
        for (name, offer) in self.extra_offers(session) {
            let info = ib_protocol::DisplayInfo {
                name,
                bounds: Region {
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 0,
                },
            };
            menu.push((info, Listed::Offer(offer)));
        }
        menu
    }

    /// Fingers act where they touch the picture when the tablet shows it;
    /// otherwise (pen-only) gestures start at the cursor. Tells the tablet
    /// whether to send two fingers as plain touch: real touch where the
    /// fingers are needs the picture under them. Runs again when the
    /// session gets or loses its picture.
    async fn set_up_touch(
        &self,
        ctl: &mut ib_transport::Control,
        session: &mut SessionState,
    ) -> anyhow::Result<()> {
        let video = session.video.is_some();
        session.touch_video = video;
        let mapping = if video {
            TouchMapping::Absolute
        } else {
            TouchMapping::AnchoredAtPointer
        };
        self.to_pen(session.pen, Input::SetTouchMapping(mapping));
        if session.minor >= ib_protocol::TOUCH_GESTURES_MINOR {
            ctl.send(&ControlMessage::TouchGestures {
                native: self.config.touch && video,
            })
            .await?;
        }
        Ok(())
    }

    /// Tells a new session what else this host offers: the keyboard and the
    /// displays. Older apps stop reading at a message they don't know, so
    /// each goes only to apps of the version that introduced it.
    async fn announce(
        &self,
        ctl: &mut ib_transport::Control,
        session: &mut SessionState,
        minor: u16,
    ) -> anyhow::Result<()> {
        if minor >= ib_protocol::KEYBOARD_MINOR {
            ctl.send(&ControlMessage::Keyboard {
                available: self.config.keyboard,
            })
            .await?;
        }
        if minor >= ib_protocol::KEY_NAMES_MINOR && self.config.keyboard {
            let [meta, ctrl, alt, shift] = crate::platform::key_names().map(String::from);
            ctl.send(&ControlMessage::KeyNames {
                meta,
                ctrl,
                alt,
                shift,
            })
            .await?;
        }
        self.send_displays(ctl, session).await
    }

    /// Tells the tablet which displays it can choose from, if there is a
    /// choice and its app understands the message (older ones stop reading
    /// at an unknown message). Its later choice is resolved against this
    /// list.
    async fn send_displays(
        &self,
        ctl: &mut ib_transport::Control,
        session: &mut SessionState,
    ) -> anyhow::Result<()> {
        session.sent = self.display_menu(session);
        if !session.display_choice || session.sent.len() < 2 {
            return Ok(());
        }
        let chosen = self.displays().chosen(session.owner);
        let current = session
            .sent
            .iter()
            .position(
                |(_, l)| matches!(l, Listed::Display(d) if (!d.primary).then_some(d.id) == chosen),
            )
            .unwrap_or(0);
        let current = u8::try_from(current).unwrap_or(0);
        let displays = session.sent.iter().map(|(info, _)| info.clone()).collect();
        ctl.send(&ControlMessage::Displays { displays, current })
            .await?;
        Ok(())
    }

    /// A session starts while the tablet should be an extra display
    /// (`--extend`, or it was one in its last session): make it one again,
    /// unless that takes an extra screen from another tablet in session.
    /// Returns whether it became one.
    fn restore_extra_display(&self, session: &mut SessionState) -> bool {
        let displays = self.displays();
        let owner = session.owner;
        if !displays.extend_wanted(owner) {
            return false;
        }
        if displays.extra_taken(owner) {
            tracing::info!(
                "every extra screen is another tablet's in session, this one shows a display"
            );
            return false;
        }
        // One left from the last session keeps its shape: the drawing
        // area (sent next) can be smaller than the screen.
        let viewport = displays
            .extra_screen(owner)
            .map_or(session.viewport, |e| e.viewport);
        let sharp = displays.sharp_wanted(owner);
        match self.extend(owner, viewport, session.client_max, sharp) {
            Ok(extra) => {
                self.show(session, &extra);
                true
            }
            Err(e) => {
                tracing::warn!("the tablet is not an extra screen: {e:#}");
                false
            }
        }
    }

    /// What the extra display should be for tablet `owner` with this
    /// drawing area and decoder limit.
    fn extra_screen(
        &self,
        owner: Owner,
        viewport: (u32, u32),
        client_max: (u32, u32),
        sharp: bool,
    ) -> crate::platform::ExtraScreen {
        let (width, height) = viewport;
        #[cfg(any(windows, target_os = "macos"))]
        let picture = crate::video::picture_size(width, height, client_max);
        #[cfg(not(any(windows, target_os = "macos")))]
        let picture = (width.min(client_max.0), height.min(client_max.1));
        let step = self.displays().step_wanted(owner, sharp);
        if !sharp {
            return crate::platform::ExtraScreen {
                viewport,
                area: viewport,
                picture,
                sharp,
                step,
            };
        }
        // As much of the drawing area as the decoder takes without scaling.
        let (long, short) = (
            client_max.0.max(client_max.1),
            client_max.0.min(client_max.1),
        );
        let area = if width >= height {
            (width.min(long), height.min(short))
        } else {
            (width.min(short), height.min(long))
        };
        crate::platform::ExtraScreen {
            viewport,
            area,
            picture: area,
            sharp,
            step,
        }
    }

    /// Makes tablet `owner` an extra display (or changes the one it is)
    /// and selects it.
    fn extend(
        &self,
        owner: Owner,
        viewport: (u32, u32),
        client_max: (u32, u32),
        sharp: bool,
    ) -> anyhow::Result<ib_capture::Display> {
        let displays = self.displays();
        let wanted = self.extra_screen(owner, viewport, client_max, sharp);
        // The OS takes a moment to add the display; GNOME asks the user
        // the first time. A tablet that loses its extra screen meanwhile is
        // told at once, so it stops using it.
        blocking(|| displays.extend(owner, wanted, &|| self.displays_changed(owner)))
            .and_then(|index| displays.switch(owner, index))
    }

    /// What the tablet's menu offers besides the displays: the kinds of
    /// extra screen it isn't using now (two when the tablet's decoder can't
    /// take its whole drawing area, so filling the tablet and a sharp
    /// picture are different things), and while it is one, a step to
    /// larger text or more space (macOS).
    fn extra_offers(&self, session: &SessionState) -> Vec<(String, Offer)> {
        let displays = self.displays();
        if !displays.extend_supported() {
            return Vec::new();
        }
        let fill = self.extra_screen(session.owner, session.viewport, session.client_max, false);
        let current = displays.extra_screen(session.owner);
        let mut offers = Vec::new();
        if let Some(extra) = current {
            for (name, step) in [
                ("larger text", extra.step.checked_sub(1)),
                (
                    "more space",
                    Some(extra.step + 1).filter(|&s| s < displays.size_steps()),
                ),
            ] {
                let Some(step) = step else { continue };
                #[cfg(target_os = "macos")]
                let (w, h) = ib_capture::points_at(extra.area.0, extra.area.1, step);
                #[cfg(not(target_os = "macos"))]
                let (w, h) = extra.area;
                offers.push((format!("Extra screen: {name} ({w}×{h})"), Offer::Size(step)));
            }
        }
        let current = current.map(|e| e.sharp);
        if fill.picture == fill.area {
            // The decoder takes it all: one kind, sharp anyway.
            if current.is_none() {
                offers.push((
                    "Use this tablet as an extra screen".into(),
                    Offer::Kind(false),
                ));
            }
            return offers;
        }
        for (name, sharp) in [
            ("Extra screen: fill the tablet", false),
            ("Extra screen: sharpest picture (thin bars)", true),
        ] {
            if current != Some(sharp) {
                offers.push((name.into(), Offer::Kind(sharp)));
            }
        }
        offers
    }

    /// Makes `display` the one this host maps the tablet to and captures.
    fn show(&self, session: &mut SessionState, display: &ib_capture::Display) {
        session.display = display.bounds;
        session.capture_on = (!display.primary).then_some(display.id);
        let route = display_route(self.displays(), display.id);
        self.to_pen(
            session.pen,
            Input::SetDisplay(display.id, display.bounds, route),
        );
        // The window and `--status` name the display each tablet shows.
        if let Some(entry) = self
            .sessions()
            .get_mut(&session.owner)
            .filter(|e| e.pen == session.pen)
            && let Some(status) = entry.status.as_mut()
        {
            status.display = Some(display.name.clone());
        }
        self.publish_tablets();
    }

    /// Tells the other sessions that `by`'s session changed the displays.
    fn displays_changed(&self, by: Owner) {
        for (fp, entry) in self.sessions().iter() {
            if *fp != by {
                let _ = entry.commands.send(Command::DisplaysChanged);
            }
        }
    }

    /// The tablet chose an entry of the display menu it was sent: another
    /// display, or to be an extra one. Move the pen and the picture there.
    async fn select_display(
        &self,
        ctl: &mut ib_transport::Control,
        session: &mut SessionState,
        index: usize,
    ) -> anyhow::Result<()> {
        let displays = self.displays();
        let owner = session.owner;
        let picked = session.sent.get(index).map(|(_, l)| l.clone());
        // The display already shown, chosen again while its picture runs
        // (a mis-tap on the current entry): restarting capture would only
        // freeze the picture while the encoder starts again. The tablet
        // gets the menu and a keyframe instead. Without a picture the
        // choice restarts capture below.
        let shown_again = matches!(&picked, Some(Listed::Display(d))
            if (!d.primary).then_some(d.id) == displays.chosen(owner))
            && displays.still_shows(owner, session.capture_on)
            && !picture_missing(
                session.video.as_ref(),
                session.video_out.as_ref().map(|(out, _)| out),
            );
        if shown_again {
            if let Some(v) = &session.video {
                v.request_keyframe();
            }
            return self.send_displays(ctl, session).await;
        }
        let offer = matches!(picked, Some(Listed::Offer(_)));
        let switched = match picked {
            Some(Listed::Offer(offer)) => {
                // Capture stops first: it may be on a display that goes away.
                Self::stop_video(session);
                let sharp = match offer {
                    Offer::Kind(sharp) => {
                        displays.set_sharp_wanted(owner, sharp);
                        displays.set_step_wanted(owner, None);
                        sharp
                    }
                    Offer::Size(step) => {
                        displays.set_step_wanted(owner, Some(step));
                        displays.sharp_wanted(owner)
                    }
                };
                self.extend(owner, session.viewport, session.client_max, sharp)
            }
            Some(Listed::Display(d)) => displays.switch_to(owner, d.id),
            None => Err(anyhow::anyhow!(
                "the tablet chose entry {index} of a shorter menu"
            )),
        };
        let chosen = match switched {
            Ok(display) => display,
            Err(e) => {
                tracing::warn!("display not changed: {e:#}");
                if !offer {
                    return self.send_displays(ctl, session).await;
                }
                // A failed offer may still have taken the extra screen
                // from another tablet, or removed it: that one looks again.
                self.displays_changed(owner);
                // Capture was stopped for the offer: it starts again on
                // the display shown, or on the main one if that went.
                if !displays.still_shows(owner, session.capture_on) {
                    let main = displays.switch(owner, 0)?;
                    self.show(session, &main);
                }
                return self.remap(ctl, session).await;
            }
        };
        tracing::info!(name = %chosen.name, bounds = ?chosen.bounds, "tablet chose a display");
        let extend = chosen.name == crate::platform::EXTRA_NAME;
        displays.set_extend_wanted(owner, extend);
        // Capture stops first: it may be running on the extra display.
        Self::stop_video(session);
        if !extend {
            blocking(|| displays.stop_extending(owner));
        }
        // The other tablets follow the change now, not after this one's
        // capture has started again.
        self.displays_changed(owner);
        self.show(session, &chosen);
        self.remap(ctl, session).await
    }

    /// Another session changed the displays or ended: if this tablet's
    /// display was taken (another tablet took its extra screen) or is gone,
    /// it moves to the main display, and the session goes on there.
    /// Otherwise a session without a picture (capture failed to open, or
    /// its pipeline stopped) tries again (its capture may work now), and
    /// the menu is sent again if it changed.
    async fn follow_displays(
        &self,
        ctl: &mut ib_transport::Control,
        session: &mut SessionState,
    ) -> anyhow::Result<()> {
        let displays = self.displays();
        let owner = session.owner;
        if displays.still_shows(owner, session.capture_on) {
            if picture_missing(
                session.video.as_ref(),
                session.video_out.as_ref().map(|(out, _)| out),
            ) {
                return self.remap(ctl, session).await;
            }
            let menu = self.display_menu(session);
            let same = menu.len() == session.sent.len()
                && menu.iter().zip(&session.sent).all(|(a, b)| a.0 == b.0);
            if !same {
                self.send_displays(ctl, session).await?;
            }
            return Ok(());
        }
        tracing::info!("this tablet's display was taken or is gone, showing the main display");
        // Capture stops first: its display may be another tablet's now.
        Self::stop_video(session);
        let main = displays.switch(owner, 0)?;
        self.show(session, &main);
        self.remap(ctl, session).await
    }

    /// The shown display changed (another one, or the extra display was
    /// reshaped): tell the tablet and start capture again on it.
    async fn remap(
        &self,
        ctl: &mut ib_transport::Control,
        session: &mut SessionState,
    ) -> anyhow::Result<()> {
        // The tablet learns the new bounds before the region inside them.
        self.send_displays(ctl, session).await?;
        // Capture is bound to a display: stop it before mapping the new
        // region, then start again there.
        Self::stop_video(session);
        let (width, height) = session.viewport;
        let region = self
            .apply_viewport(ctl, session.pen, session.display, width, height)
            .await?;
        self.restart_video(session, region);
        if session.video.is_some() != session.touch_video {
            self.set_up_touch(ctl, session).await?;
        }
        Ok(())
    }

    /// The drawing area of a tablet that is an extra display changed (it
    /// was rotated, or reported its real area after connecting): give the
    /// display that shape. Returns whether it changed.
    fn reshape_extra_display(&self, session: &mut SessionState) -> bool {
        let displays = self.displays();
        let owner = session.owner;
        let (width, height) = session.viewport;
        let Some(made_for) = displays.extra_screen(owner) else {
            return false;
        };
        if !displays.extend_wanted(owner)
            || made_for.viewport == (width, height)
            || width == 0
            || height == 0
        {
            return false;
        }
        match self.extend(owner, (width, height), session.client_max, made_for.sharp) {
            Ok(extra) => {
                tracing::info!(bounds = ?extra.bounds, "the extra display follows the tablet's shape");
                self.show(session, &extra);
                true
            }
            Err(e) => {
                tracing::warn!("the extra display kept its shape: {e:#}");
                false
            }
        }
    }

    /// Asks the pen thread to tell session `pen` of tablet `owner` whether
    /// the pen is on another tablet, through the session's commands. The
    /// pen thread holds only a weak sender, so the session still ends when
    /// the host drops its own.
    fn watch_pen(&self, owner: Owner, pen: SessionId) {
        let Some(commands) = self
            .sessions()
            .get(&owner)
            .filter(|e| e.pen == pen)
            .map(|e| e.commands.downgrade())
        else {
            return;
        };
        let watch = PenWatch(Box::new(move |elsewhere| {
            if let Some(commands) = commands.upgrade() {
                let _ = commands.send(Command::PenElsewhere(elsewhere));
            }
        }));
        self.to_pen(pen, Input::WatchPen(watch));
    }

    /// Picks the region of `display` (its bounds) for the tablet's current
    /// viewport and tells both the pen thread and the tablet.
    async fn apply_viewport(
        &self,
        ctl: &mut ib_transport::Control,
        pen: SessionId,
        display: Region,
        width: u32,
        height: u32,
    ) -> anyhow::Result<Region> {
        let region = ib_geometry::region_for_viewport(display, width, height);
        tracing::info!(width, height, ?region, "tablet viewport");
        self.set_region(ctl, pen, None, region).await?;
        Ok(region)
    }

    /// Maps `region` everywhere at once: pen, video capture, and the tablet.
    async fn set_region(
        &self,
        ctl: &mut ib_transport::Control,
        pen: SessionId,
        video: Option<&VideoPipeline>,
        region: Region,
    ) -> anyhow::Result<()> {
        self.to_pen(pen, Input::SetRegion(region));
        if let Some(v) = video {
            v.set_region(region);
        }
        ctl.send(&ControlMessage::SetRegion(region)).await?;
        Ok(())
    }

    /// Carries out a command to the session (`None`: every sender is
    /// gone). Returns why the session stops, if it does.
    async fn obey(
        &self,
        ctl: &mut ib_transport::Control,
        session: &mut SessionState,
        command: Option<Command>,
    ) -> anyhow::Result<Option<Stop>> {
        match command {
            Some(Command::DisplaysChanged) => self.follow_displays(ctl, session).await?,
            Some(Command::PenElsewhere(elsewhere)) => {
                tracing::debug!(
                    elsewhere,
                    "telling the tablet whether the pen is on another one"
                );
                ctl.send(&ControlMessage::PenElsewhere { elsewhere })
                    .await?;
            }
            Some(Command::Stop(why)) => return Ok(Some(why)),
            None => return Ok(Some(Stop::Replaced)),
        }
        Ok(None)
    }

    /// Tells the tablet (protocol 0.9 `Encoder`) which encoder its picture
    /// comes from, unless it was told of this one last.
    async fn tell_encoder(
        ctl: &mut ib_transport::Control,
        session: &mut SessionState,
        info: ib_encode::EncoderInfo,
    ) -> anyhow::Result<()> {
        if session.told_encoder.as_ref() == Some(&info) {
            return Ok(());
        }
        tracing::info!(
            encoder = %info.name,
            software = info.software,
            first_choice = info.first_choice,
            "telling the tablet the video encoder"
        );
        ctl.send(&ControlMessage::Encoder {
            name: info.name.clone(),
            software: info.software,
            first_choice: info.first_choice,
        })
        .await?;
        session.told_encoder = Some(info);
        Ok(())
    }

    /// Handles the tablet's messages until it leaves or a command stops the
    /// session; then returns why it was stopped.
    #[expect(
        clippy::too_many_lines,
        reason = "one arm per message the tablet sends"
    )]
    async fn control_loop(
        &self,
        ctl: &mut ib_transport::Control,
        session: &mut SessionState,
        commands: &mut tokio::sync::mpsc::UnboundedReceiver<Command>,
    ) -> anyhow::Result<Option<Stop>> {
        let pen = session.pen;
        loop {
            // Waiting for a message is the only place a command breaks
            // in. Receiving is cancel-safe: a message half there when a
            // command wins is read whole on the next turn. Sending is never
            // raced, a half-sent message would break the stream.
            let msg = tokio::select! {
                msg = ctl.recv() => msg?,
                command = commands.recv() => match self.obey(ctl, session, command).await? {
                    Some(why) => return Ok(Some(why)),
                    None => continue,
                },
                Some(info) = session.encoder_news.recv() => {
                    Self::tell_encoder(ctl, session, info).await?;
                    continue;
                }
            };
            match msg {
                ControlMessage::PenTransition(s) => {
                    self.to_pen(pen, Input::Transition(s));
                }
                ControlMessage::Ping { t0_us } => {
                    let t1_us = now_us();
                    ctl.send(&ControlMessage::Pong {
                        t0_us,
                        t1_us,
                        t2_us: now_us(),
                    })
                    .await?;
                }
                ControlMessage::Touch(contacts) => {
                    self.to_pen(pen, Input::Touch(contacts));
                }
                ControlMessage::Scroll {
                    x,
                    y,
                    dx,
                    dy,
                    t_us,
                    end,
                } => {
                    self.to_pen(
                        pen,
                        Input::Scroll {
                            x,
                            y,
                            dx,
                            dy,
                            t_us,
                            end,
                        },
                    );
                }
                ControlMessage::Text(text) if self.config.keyboard => {
                    if text.len() <= ib_protocol::MAX_TEXT_LEN {
                        self.to_pen(pen, Input::Text(text));
                    }
                }
                ControlMessage::Key { key, modifiers } if self.config.keyboard => {
                    self.to_pen(pen, Input::Key(key, modifiers));
                }
                ControlMessage::Viewport { width, height } => {
                    session.aspect = f64::from(width.max(1)) / f64::from(height.max(1));
                    session.viewport = (width, height);
                    if self.reshape_extra_display(session) {
                        self.displays_changed(session.owner);
                        self.remap(ctl, session).await?;
                    } else {
                        let region = self
                            .apply_viewport(ctl, pen, session.display, width, height)
                            .await?;
                        if let Some(v) = &session.video {
                            v.set_region(region);
                        }
                    }
                }
                ControlMessage::Addresses(addrs) => {
                    self.remember_addresses(session, &addrs).await;
                }
                ControlMessage::RequestView(requested) => {
                    let region =
                        ib_geometry::clamp_view(session.display, requested, session.aspect);
                    tracing::info!(?requested, ?region, "tablet view");
                    self.set_region(ctl, pen, session.video.as_ref(), region)
                        .await?;
                }
                ControlMessage::RequestKeyframe => {
                    if let Some(v) = &session.video {
                        v.request_keyframe();
                    }
                }
                ControlMessage::BitrateHint { kbps } => {
                    if let Some(v) = &session.video {
                        v.set_bitrate(kbps);
                    }
                }
                ControlMessage::SelectDisplay { index } => {
                    self.select_display(ctl, session, usize::from(index))
                        .await?;
                }
                ControlMessage::Goodbye => return Ok(None),
                other => tracing::debug!(?other, "ignored control message"),
            }
        }
    }
}

/// Runs `work`, which blocks its thread for a while (an extra screen
/// appearing, capture starting or stopping), without holding up other
/// tasks: on a multi-threaded runtime the worker's other tasks move to
/// another thread meanwhile.
fn blocking<T>(work: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(rt) if rt.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(work)
        }
        _ => work(),
    }
}

/// How the pen reaches display `id`: whether it is an extra screen (and
/// which), that screen's own input session (Linux portal) and how long it
/// lives (so the Linux sink frees its pen devices once it goes). Looked up
/// by the session, so the pen thread never waits for the display model.
/// Waits for no reshape of an extra screen (see
/// [`Displays::extra_input_sink`]).
fn display_route(displays: &Displays, id: u64) -> ib_inject::DisplayRoute {
    let extra_screen = displays.extra_index(id);
    ib_inject::DisplayRoute {
        extra_screen,
        own_input: extra_screen.and_then(|_| displays.extra_input_sink(id)),
        alive: extra_screen.and_then(|_| displays.extra_alive(id)),
    }
}

/// How a session starts, from the accept loop and the display model.
struct Started {
    transport: TransportKind,
    /// The display it shows first.
    shown: Option<ib_capture::Display>,
    /// The session, as the pen thread knows it.
    pen: SessionId,
    last_pen: Arc<PenUse>,
}

impl crate::links::LinkHost for Host {
    fn tcp_addr(&self) -> Option<SocketAddr> {
        self.endpoint.tcp_addr()
    }

    fn tcp_handshake_failure(&self, from: SocketAddr) -> Option<ib_transport::HandshakeFailure> {
        self.endpoint.tcp_handshake_failure(from)
    }

    fn addresses(&self, tablet: ib_transport::Fingerprint) -> Vec<SocketAddr> {
        self.store
            .try_lock()
            .map_or_else(|_| Vec::new(), |s| s.addresses(tablet))
    }

    fn dial<'a>(
        &'a self,
        addr: SocketAddr,
        tablets: Vec<ib_transport::Fingerprint>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<bool>> + Send + 'a>>
    {
        Box::pin(async move {
            let dial = self.endpoint.dial(addr, tablets);
            let conn = tokio::time::timeout(std::time::Duration::from_millis(1500), dial)
                .await
                .map_err(|_| anyhow::anyhow!("timed out"))??;
            if self.dialed_tx.send(conn).await.is_err() {
                return Ok(false); // the host is shutting down
            }
            // Let the accept loop start that session before looking again,
            // so the tablet isn't dialled twice. While sessions run the
            // links pace their dialling instead: an idle tablet that
            // declines must not hold up the other links.
            if self.sessions().is_empty() {
                tokio::time::sleep(DIALED_SETTLE).await;
            }
            Ok(true)
        })
    }
}

/// Addresses to put in the QR code (the only way a tablet learns them;
/// it keeps the code it scanned): see [`order_addrs`].
pub fn advertised_addrs(port: u16) -> Vec<SocketAddr> {
    let interfaces = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| !i.is_loopback())
        .filter_map(|i| match i.ip() {
            IpAddr::V4(ip) => Some((i.name, ip)),
            IpAddr::V6(_) => None,
        });
    order_addrs(interfaces)
        .into_iter()
        .take(4)
        .map(|ip| SocketAddr::new(IpAddr::V4(ip), port))
        .collect()
}

/// The IPv4 addresses of these interfaces (name, address) in the order a
/// tablet should try them: likely USB-tethering links first (Android's
/// tether ranges), so a tablet on a cable connects over it, then the
/// local network, and VPNs and other tunnels last: a tablet is rarely on
/// the same VPN, and each address that doesn't answer costs it seconds.
/// Without loopback, link-local addresses and repeats.
fn order_addrs(interfaces: impl IntoIterator<Item = (String, Ipv4Addr)>) -> Vec<Ipv4Addr> {
    let mut v4: Vec<(u8, Ipv4Addr)> = Vec::new();
    for (name, ip) in interfaces {
        if ip.is_loopback() || ip.is_link_local() || v4.iter().any(|(_, seen)| *seen == ip) {
            continue;
        }
        let rank = if is_probably_tether(ip) {
            0
        } else if is_probably_tunnel(&name, ip) {
            2
        } else {
            1
        };
        v4.push((rank, ip));
    }
    v4.sort_by_key(|(rank, _)| *rank);
    v4.into_iter().map(|(_, ip)| ip).collect()
}

fn is_probably_tether(ip: std::net::Ipv4Addr) -> bool {
    let o = ip.octets();
    // Classic Android RNDIS tethering subnets.
    o[0] == 192 && o[1] == 168 && (o[2] == 42 || o[2] == 43 || o[2] == 44)
}

/// A VPN or other tunnel: by the interface's name (macOS `utun`, Linux
/// `tun`/`tap`/`wg`/`ppp`, Tailscale, ZeroTier, IPsec, and on Windows the
/// adapter's friendly name when it names its VPN: OpenVPN, `WireGuard`,
/// Cisco `AnyConnect`, `GlobalProtect`), or by a shared address
/// (100.64.0.0/10, used by Tailscale and carrier NAT). A Windows VPN
/// adapter left with a generic name ("Ethernet 3") isn't recognised.
fn is_probably_tunnel(name: &str, ip: Ipv4Addr) -> bool {
    const PREFIXES: [&str; 10] = [
        "utun",
        "tun",
        "tap",
        "wg",
        "wireguard",
        "tailscale",
        "zt",
        "zerotier",
        "ppp",
        "ipsec",
    ];
    /// Anywhere in the name: Windows names adapters in words.
    const WORDS: [&str; 8] = [
        "vpn",
        "tap-windows",
        "wintun",
        "tunnel",
        "anyconnect",
        "pangp",
        "wireguard",
        "tailscale",
    ];
    let name = name.to_ascii_lowercase();
    let o = ip.octets();
    let shared = o[0] == 100 && (64..128).contains(&o[1]);
    shared || PREFIXES.iter().any(|p| name.starts_with(p)) || WORDS.iter().any(|w| name.contains(w))
}

/// Whether `conn` came in over a USB cable (`adb reverse`, an iPad's
/// relay, or tethering).
fn over_usb(conn: &Connection) -> bool {
    let tablets: Vec<Ipv4Addr> = crate::usb::tether_links()
        .iter()
        .map(|l| l.tablet)
        .collect();
    transport_of(conn.remote_addr().ip(), conn.is_tcp(), &tablets) == TransportKind::Usb
}

/// The link an incoming connection came over: a tablet on this computer's
/// loopback came through `adb reverse`, one at a tethering link's tablet
/// address dialled in over the cable; anything else is the network.
fn transport_of(remote: IpAddr, tcp: bool, tether_tablets: &[Ipv4Addr]) -> TransportKind {
    let remote = remote.to_canonical();
    let over_adb = tcp && remote.is_loopback();
    let over_tether = matches!(remote, IpAddr::V4(v4) if tether_tablets.contains(&v4));
    if over_adb || over_tether {
        TransportKind::Usb
    } else {
        TransportKind::Wifi
    }
}

/// Whether a session lacks its picture: it sends video (`out`, still
/// open), but its pipeline (`video`) never started or has stopped.
/// `false` once the stream to the tablet is closed.
fn picture_missing(
    video: Option<&VideoPipeline>,
    out: Option<&tokio::sync::mpsc::Sender<VideoChunk>>,
) -> bool {
    out.is_some_and(|o| !o.is_closed()) && video.is_none_or(|v| !v.running())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Generous bound on each network wait in these tests: they fail
    /// instead of hanging, and a slow CI runner doesn't make them flaky.
    const TEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

    /// `fut`, or a panic that names the caller's line after [`TEST_TIMEOUT`].
    #[track_caller]
    fn within<F: Future>(fut: F) -> impl Future<Output = F::Output> {
        let at = std::panic::Location::caller();
        async move {
            tokio::time::timeout(TEST_TIMEOUT, fut)
                .await
                .unwrap_or_else(|_| panic!("timed out after {TEST_TIMEOUT:?} at {at}"))
        }
    }

    /// Polls `done` until it holds, within [`TEST_TIMEOUT`].
    #[track_caller]
    fn until(done: impl Fn() -> bool) -> impl Future<Output = ()> {
        within(async move {
            while !done() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
    }

    #[test]
    fn incoming_links_are_classified() {
        let tether = [Ipv4Addr::new(192, 168, 152, 140)];
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert_eq!(
            transport_of(ip("127.0.0.1"), true, &[]),
            TransportKind::Usb,
            "adb reverse"
        );
        assert_eq!(
            transport_of(ip("127.0.0.1"), false, &[]),
            TransportKind::Wifi
        );
        assert_eq!(
            transport_of(ip("::ffff:192.168.152.140"), false, &tether),
            TransportKind::Usb,
            "dialled in over tethering (IPv4-mapped)"
        );
        assert_eq!(
            transport_of(ip("10.200.71.98"), false, &tether),
            TransportKind::Wifi
        );
    }

    /// A tablet's handshake with the host, as the app does it on its own
    /// (it doesn't take over).
    async fn join(
        conn: &Connection,
        secret: Option<PairingSecret>,
    ) -> Result<ib_protocol::HostHello, ib_session::SessionError> {
        let (r, ctl) = join_as(
            conn,
            secret,
            "Tablet",
            ib_protocol::PROTOCOL_VERSION.minor,
            false,
        )
        .await;
        // The control stream must outlive the handshake.
        std::mem::forget(ctl);
        r
    }

    /// The handshake of the tablet `name` with an app of protocol 0.`minor`
    /// (whose user asked for the connection, with `take_over`). Returns its
    /// control stream too.
    async fn join_as(
        conn: &Connection,
        secret: Option<PairingSecret>,
        name: &str,
        minor: u16,
        take_over: bool,
    ) -> (
        Result<ib_protocol::HostHello, ib_session::SessionError>,
        ib_transport::Control,
    ) {
        let mut ctl = conn.open_control().await.unwrap();
        let hello = ib_protocol::ClientHello {
            version: ib_protocol::ProtocolVersion {
                major: ib_protocol::PROTOCOL_VERSION.major,
                minor,
            },
            device_name: name.into(),
            caps: Capabilities {
                video_codecs: vec![],
                max_width: 1920,
                max_height: 1080,
                max_fps: 60,
                pen: PenFeatures::default(),
            },
            screen_width: 1920,
            screen_height: 1200,
        };
        let pair = secret.map(|s| (s.0, name.to_owned()));
        let r = ib_session::client_handshake(&mut ctl, hello, pair, take_over).await;
        (r, ctl)
    }

    /// An iPad on the USB cable: the host dials it through usbmuxd (a
    /// stand-in here), relays into its own TCP listener, and the tablet
    /// pairs and runs its session as a USB one.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn an_ipad_on_usb_pairs_through_usbmuxd() {
        let (host, identity, addr, offer) = running_host().await;
        let dir = std::env::temp_dir().join(format!("ib-ipad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mux = crate::usbmux::tests::fake_usbmuxd(&dir.join("mux.sock"));
        let tablet = ib_transport::UsbmuxListener::bind(
            &Identity::generate().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
            [identity.fingerprint()],
        )
        .unwrap();
        let port = tablet.local_addr().unwrap().port();
        let _ = addr;
        host.add_link(Arc::new(crate::links::UsbmuxLink::new(mux, port)));
        let conn = within(tablet.accept()).await.unwrap();
        let hello = within(join(&conn, Some(offer.secret))).await.unwrap();
        assert_eq!(hello.transport, ib_protocol::TransportKind::Usb);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An iPad on the cable that waits for another computer refuses this
    /// host: the link learns it from the host's TLS listener (and says so
    /// once in the log).
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn an_ipad_waiting_for_another_computer_is_noticed() {
        let (host, _identity, _addr, _offer) = running_host().await;
        let dir = std::env::temp_dir().join(format!("ib-ipad-other-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mux = crate::usbmux::tests::fake_usbmuxd(&dir.join("mux.sock"));
        let other_computer = Identity::generate().unwrap();
        let tablet = ib_transport::UsbmuxListener::bind(
            &Identity::generate().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
            [other_computer.fingerprint()],
        )
        .unwrap();
        let port = tablet.local_addr().unwrap().port();
        tokio::spawn(async move { while tablet.accept().await.is_err() {} });
        let link = Arc::new(crate::links::UsbmuxLink::new(mux, port));
        host.add_link(link.clone());
        within(until(|| link.waiting(7))).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A host on a loopback port with pairing open.
    async fn host() -> (Identity, SocketAddr, PairingOffer) {
        let (_, identity, addr, offer) = running_host().await;
        (identity, addr, offer)
    }

    /// [`host`], keeping a handle on it.
    async fn running_host() -> (Arc<Host>, Identity, SocketAddr, PairingOffer) {
        running_host_of(1).await
    }

    /// [`running_host`] with up to `max` sessions at once.
    async fn running_host_of(max: usize) -> (Arc<Host>, Identity, SocketAddr, PairingOffer) {
        let (host, identity) = idle_host(max);
        let addr = host.local_addr().unwrap();
        let offer = host.open_pairing().await.unwrap();
        tokio::spawn(host.clone().run(|_| {}));
        (host, identity, addr, offer)
    }

    /// A host of up to `max` sessions that doesn't run yet.
    fn idle_host(max: usize) -> (Arc<Host>, Identity) {
        let identity = Identity::generate().unwrap();
        let config = HostConfig {
            host_name: "Host".into(),
            bind: "127.0.0.1:0".parse().unwrap(),
            region: Region {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            pen_features: PenFeatures::default(),
            keyboard: false,
            touch: false,
            video: false,
            max_sessions: max,
        };
        let (pen, pen_rx) = std::sync::mpsc::channel();
        std::mem::forget(pen_rx); // nobody reads the pen in these tests
        let host = Host::new(identity.clone(), config, PairingStore::in_memory(), pen).unwrap();
        (host, identity)
    }

    /// A cable link that only notes whom the host wants at each look.
    #[derive(Debug, Default)]
    struct Recorder(std::sync::Mutex<Vec<crate::links::Want>>);

    impl crate::links::CableLink for Recorder {
        fn name(&self) -> &'static str {
            "recorder"
        }
        fn reach<'a>(
            &'a self,
            want: &'a crate::links::Want,
            _host: &'a dyn crate::links::LinkHost,
        ) -> crate::links::LinkFuture<'a> {
            self.0.lock().unwrap().push(want.clone());
            Box::pin(async {})
        }
    }

    /// A cable link to one tablet's cable listener, dialled as the real
    /// links do: paced while sessions run, at once when hurried.
    #[derive(Debug)]
    struct OneCable {
        addr: SocketAddr,
        pace: crate::links::Pace<SocketAddr>,
    }

    impl crate::links::CableLink for OneCable {
        fn name(&self) -> &'static str {
            "one cable"
        }
        fn reach<'a>(
            &'a self,
            want: &'a crate::links::Want,
            host: &'a dyn crate::links::LinkHost,
        ) -> crate::links::LinkFuture<'a> {
            Box::pin(async move {
                let tablets = want.tablets();
                if !tablets.is_empty() && self.pace.due(self.addr, want.busy()) {
                    let _ = host.dial(self.addr, tablets).await;
                }
            })
        }
        fn hurry(&self) {
            self.pace.clear();
        }
    }

    /// One tablet at a time, Pad B in session. Pad A sits on its home
    /// screen on the cable, which the host dialled a moment ago (A
    /// declined, busy). A's user taps the computer: A connects over Wi-Fi
    /// and holds that connection unused, waiting for the cable (`ib-ffi`'s
    /// `prefer_cable`). The host dials the cable at once, not at its busy
    /// pace or next look, and A takes the computer over there: one
    /// take-over, over the cable.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_tablet_connecting_over_wifi_is_dialled_on_its_cable_at_once() {
        let (host, identity, addr, _) = running_host().await;
        let a = paired_as(&host, &identity, addr, "Pad A").await;
        let b = paired_as(&host, &identity, addr, "Pad B").await;
        let minor = ib_protocol::PROTOCOL_VERSION.minor;
        let (_b, r, mut b_ctl) = connect_as(&identity, addr, &b, "Pad B", minor, false).await;
        r.unwrap();
        in_session(&host, "Pad B").await;

        let cable = ib_transport::TabletListener::bind(
            &a,
            "127.0.0.1:0".parse().unwrap(),
            [identity.fingerprint()],
        )
        .unwrap();
        let cable_addr = cable.local_addr().unwrap();
        host.add_link(Arc::new(OneCable {
            addr: cable_addr,
            pace: crate::links::Pace::default(),
        }));
        let idle = within(cable.accept()).await.unwrap().unwrap();
        let (r, _) = within(join_as(&idle, None, "Pad A", minor, false)).await;
        assert!(r.is_err(), "A declines while idle: {r:?}");

        // The links' next look is about a second away, the next busy dial
        // to A a few seconds.
        let wifi = ib_transport::ClientEndpoint::new(a.clone()).unwrap();
        let held = within(wifi.connect(addr, identity.fingerprint()))
            .await
            .unwrap();
        let tapped = std::time::Instant::now();
        let on_cable = within(cable.accept()).await.unwrap().unwrap();
        let waited = tapped.elapsed();
        assert!(
            waited < std::time::Duration::from_millis(500),
            "the cable was dialled {waited:?} after the tap"
        );
        held.close("the USB cable answered");
        let (r, _a_ctl) = within(join_as(&on_cable, None, "Pad A", minor, true)).await;
        r.unwrap();
        let by = wait_for(&mut b_ctl, |m| match m {
            ControlMessage::TakenOver { by } => Some(by),
            _ => None,
        })
        .await;
        assert_eq!(by, "Pad A");
        in_session(&host, "Pad A").await;
        let sessions = host.sessions();
        assert_eq!(sessions.len(), 1);
        assert_eq!(
            sessions[&a.fingerprint()].conn.remote_addr(),
            cable_addr,
            "the session runs over the cable"
        );
    }

    /// A tablet that held its network connection and took the cable
    /// instead closes it before it says hello: on the host that is not a
    /// failure worth a warning, over QUIC or TCP. Other failures are.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_held_connection_the_tablet_closes_is_not_a_warning() {
        let (host, identity) = idle_host(1);
        let addr = host.local_addr().unwrap();
        let tcp = host.tcp_addr().unwrap();
        let wifi = ib_transport::ClientEndpoint::new(Identity::generate().unwrap()).unwrap();
        for over_tcp in [false, true] {
            let connect = async {
                if over_tcp {
                    wifi.connect_tcp(tcp, identity.fingerprint()).await
                } else {
                    wifi.connect(addr, identity.fingerprint()).await
                }
            };
            let (held, incoming) = within(Box::pin(async {
                tokio::join!(connect, host.endpoint.accept())
            }))
            .await;
            held.unwrap().close("the USB cable answered");
            let conn = incoming.unwrap().unwrap();
            assert_eq!(conn.is_tcp(), over_tcp);
            let e = within(host.clone().authenticate(conn)).await.unwrap_err();
            assert!(closed_by_tablet(&e), "TCP: {over_tcp}: {e:#}");
        }
        let late = anyhow::anyhow!("no handshake within 5 s");
        assert!(!closed_by_tablet(&late));
        let refused = anyhow::Error::from(ib_session::SessionError::Rejected(
            ib_protocol::RejectReason::BadPairingSecret,
        ));
        assert!(!closed_by_tablet(&refused));
    }

    /// The cable links are asked for any paired tablet while no session
    /// runs, and for the current tablet while its session is on Wi-Fi.
    #[tokio::test(flavor = "multi_thread")]
    async fn cable_links_are_asked_for_the_tablets_the_host_wants() {
        use crate::links::Want;
        let (host, identity, addr, offer) = running_host().await;
        let recorder = Arc::new(Recorder::default());
        host.add_link(recorder.clone());
        tokio::time::sleep(std::time::Duration::from_millis(1300)).await;
        assert_eq!(recorder.0.lock().unwrap().last(), Some(&Want::Any(vec![])));

        let tablet = Identity::generate().unwrap();
        let wifi = ib_transport::ClientEndpoint::new(tablet.clone()).unwrap();
        let conn = within(wifi.connect(addr, identity.fingerprint()))
            .await
            .unwrap();
        within(join(&conn, Some(offer.secret))).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(2300)).await;
        let asked = recorder.0.lock().unwrap().clone();
        let upgrade = [tablet.fingerprint()];
        assert!(
            asked.iter().any(|w| matches!(w, Want::Busy { upgrade: u, others, .. } if *u == upgrade && others.is_empty())),
            "{asked:?}"
        );
    }

    /// With two tablets paired, the one in a Wi-Fi session is wanted on
    /// the cable at every look, next to the other: a link can't tell
    /// which tablet a cable leads to, so whenever its pace lets a dial out,
    /// the dial must accept the current tablet, or plugging it in would
    /// wait for a look where both happen to line up.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_tablet_on_wifi_is_wanted_on_the_cable_at_every_look() {
        use crate::links::Want;
        let (host, identity, addr, _) = running_host().await;
        let a = paired_as(&host, &identity, addr, "Pad A").await;
        let b = paired_as(&host, &identity, addr, "Pad B").await;
        let (_conn, r, _ctl) = connect_as(
            &identity,
            addr,
            &a,
            "Pad A",
            ib_protocol::PROTOCOL_VERSION.minor,
            false,
        )
        .await;
        r.unwrap();
        until(|| host.status.borrow().tablet().is_some()).await;

        let recorder = Arc::new(Recorder::default());
        host.add_link(recorder.clone());
        tokio::time::sleep(std::time::Duration::from_millis(3500)).await;
        let asked = recorder.0.lock().unwrap().clone();
        assert!(asked.len() >= 3, "{asked:?}");
        for want in &asked {
            assert!(
                matches!(want, Want::Busy { others, upgrade, .. }
                    if *others == [b.fingerprint()] && *upgrade == [a.fingerprint()]),
                "{asked:?}"
            );
            assert_eq!(want.tablets(), [b.fingerprint(), a.fingerprint()]);
        }
    }

    /// A tablet in a Wi-Fi session plugs in the USB cable: the host dials it
    /// there and the session moves onto the cable, ending the Wi-Fi one.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_wifi_session_moves_to_the_usb_cable() {
        let (host, identity, addr, offer) = running_host().await;
        let tablet = Identity::generate().unwrap();
        let wifi = ib_transport::ClientEndpoint::new(tablet.clone()).unwrap();
        let old = within(wifi.connect(addr, identity.fingerprint()))
            .await
            .unwrap();
        within(join(&old, Some(offer.secret))).await.unwrap();

        // What usb_loop does once it finds the tethering link.
        let listener = ib_transport::TabletListener::bind(
            &tablet,
            "127.0.0.1:0".parse().unwrap(),
            [identity.fingerprint()],
        )
        .unwrap();
        let usb_addr = listener.local_addr().unwrap();
        let dialed = host.endpoint.dial(usb_addr, vec![tablet.fingerprint()]);
        let (dialed, accepted) = within(async { tokio::join!(dialed, listener.accept()) }).await;
        within(host.dialed_tx.send(dialed.unwrap())).await.unwrap();
        let usb = accepted.unwrap().unwrap();
        within(join(&usb, None)).await.unwrap();
        within(old.closed()).await;
    }

    /// An app that was killed leaves its session open on the host until the
    /// idle timeout. The same tablet connecting again must get in at once.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reconnecting_tablet_replaces_its_dead_session() {
        let (identity, addr, offer) = host().await;
        let tablet = Identity::generate().unwrap();
        let first = ib_transport::ClientEndpoint::new(tablet.clone()).unwrap();
        let old = within(first.connect(addr, identity.fingerprint()))
            .await
            .unwrap();
        within(join(&old, Some(offer.secret))).await.unwrap();

        // The first session stays open; the tablet connects again. Waiting
        // for the old session would never end (its client keeps it alive),
        // so the generous bound only stops a hang.
        let second = ib_transport::ClientEndpoint::new(tablet).unwrap();
        let conn = within(second.connect(addr, identity.fingerprint()))
            .await
            .unwrap();
        within(join(&conn, None)).await.unwrap();
        within(old.closed()).await;
    }

    /// Seen with the iPad: reconnecting, it dialled on the cable and the
    /// network at once, the cable won, and the tablet dropped the network
    /// connection before its handshake. The host had already ended the
    /// cable's new session for it, as the tablet's previous one. A
    /// connection the tablet drops before it is admitted ends nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_connection_dropped_before_its_handshake_leaves_the_session() {
        let (identity, addr, offer) = host().await;
        let tablet = Identity::generate().unwrap();
        let first = ib_transport::ClientEndpoint::new(tablet.clone()).unwrap();
        let session = within(first.connect(addr, identity.fingerprint()))
            .await
            .unwrap();
        within(join(&session, Some(offer.secret))).await.unwrap();

        let second = ib_transport::ClientEndpoint::new(tablet).unwrap();
        let dropped = within(second.connect(addr, identity.fingerprint()))
            .await
            .unwrap();
        dropped.close("the USB cable answered");
        let ended =
            tokio::time::timeout(std::time::Duration::from_millis(500), session.closed()).await;
        assert!(ended.is_err(), "the session ended");
    }

    /// A paired tablet and its session ending, on a running host.
    async fn paired_tablet(
        host: &Host,
        identity: &Identity,
        addr: SocketAddr,
        offer: &PairingOffer,
    ) -> Identity {
        let tablet = Identity::generate().unwrap();
        let endpoint = ib_transport::ClientEndpoint::new(tablet.clone()).unwrap();
        let conn = within(endpoint.connect(addr, identity.fingerprint()))
            .await
            .unwrap();
        within(join(&conn, Some(offer.secret))).await.unwrap();
        conn.close("done");
        until(|| host.sessions().is_empty()).await;
        tablet
    }

    /// Checks that the paired `tablet` gets in while a silent peer is
    /// connected, and that the paired tablets aren't locked away
    /// meanwhile. Were the silent peer to hold the session, the tablet
    /// would wait for as long as it stays: [`within`] catches that, as
    /// [`TEST_TIMEOUT`] is twice [`HANDSHAKE_TIMEOUT`].
    async fn gets_in_past(host: &Host, identity: &Identity, addr: SocketAddr, tablet: Identity) {
        // Let the host take up the silent peer.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            host.store.try_lock().is_ok(),
            "the pairing store is locked while a peer is silent"
        );
        let endpoint = ib_transport::ClientEndpoint::new(tablet).unwrap();
        let conn = within(endpoint.connect(addr, identity.fingerprint()))
            .await
            .unwrap();
        within(join(&conn, None)).await.unwrap();
    }

    /// A peer that connects over QUIC and never opens its control stream
    /// must not keep a paired tablet out.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_silent_quic_peer_does_not_keep_the_session_slot() {
        let (host, identity, addr, offer) = running_host().await;
        let tablet = paired_tablet(&host, &identity, addr, &offer).await;
        let stranger = ib_transport::ClientEndpoint::new(Identity::generate().unwrap()).unwrap();
        let silent = within(stranger.connect(addr, identity.fingerprint()))
            .await
            .unwrap();
        gets_in_past(&host, &identity, addr, tablet).await;
        within(silent.closed()).await;
    }

    /// A peer that connects over TCP (the control stream exists at once)
    /// and sends nothing must not keep a paired tablet out.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_silent_tcp_peer_does_not_keep_the_session_slot() {
        let (host, identity, addr, offer) = running_host().await;
        let tablet = paired_tablet(&host, &identity, addr, &offer).await;
        let stranger = ib_transport::ClientEndpoint::new(Identity::generate().unwrap()).unwrap();
        let silent = within(stranger.connect_tcp(host.tcp_addr().unwrap(), identity.fingerprint()))
            .await
            .unwrap();
        gets_in_past(&host, &identity, addr, tablet).await;
        within(silent.closed()).await;
    }

    /// Strangers that keep connecting must not keep a paired tablet out:
    /// it gets in while one stranger authenticates, and the next stranger
    /// is closed as busy.
    #[tokio::test(flavor = "multi_thread")]
    async fn strangers_cannot_push_a_waiting_tablet_out() {
        let (host, identity, addr, offer) = running_host().await;
        let tablet = paired_tablet(&host, &identity, addr, &offer).await;
        let stranger = ib_transport::ClientEndpoint::new(Identity::generate().unwrap()).unwrap();
        let silent = within(stranger.connect(addr, identity.fingerprint()))
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let endpoint = ib_transport::ClientEndpoint::new(tablet).unwrap();
        let conn = within(endpoint.connect(addr, identity.fingerprint()))
            .await
            .unwrap();
        let joined = tokio::spawn(async move { within(join(&conn, None)).await });
        // Let the host queue the tablet before the next stranger comes.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let next = ib_transport::ClientEndpoint::new(Identity::generate().unwrap()).unwrap();
        let pushy = within(next.connect(addr, identity.fingerprint()))
            .await
            .unwrap();
        within(pushy.closed()).await;

        within(joined).await.unwrap().unwrap();
        within(silent.closed()).await;
    }

    /// A host with pairing open, and a tablet named `name` paired with it
    /// (its pairing session over).
    async fn paired_as(host: &Host, identity: &Identity, addr: SocketAddr, name: &str) -> Identity {
        let offer = host.open_pairing().await.unwrap();
        let tablet = Identity::generate().unwrap();
        let endpoint = ib_transport::ClientEndpoint::new(tablet.clone()).unwrap();
        let conn = within(endpoint.connect(addr, identity.fingerprint()))
            .await
            .unwrap();
        let (r, _ctl) = within(join_as(
            &conn,
            Some(offer.secret),
            name,
            ib_protocol::PROTOCOL_VERSION.minor,
            true,
        ))
        .await;
        r.unwrap();
        conn.close("done");
        until(|| host.sessions().is_empty()).await;
        tablet
    }

    /// `tablet` connects as `name` with an app of protocol 0.`minor`.
    async fn connect_as(
        identity: &Identity,
        addr: SocketAddr,
        tablet: &Identity,
        name: &str,
        minor: u16,
        take_over: bool,
    ) -> (
        Connection,
        Result<ib_protocol::HostHello, ib_session::SessionError>,
        ib_transport::Control,
    ) {
        let endpoint = ib_transport::ClientEndpoint::new(tablet.clone()).unwrap();
        let conn = within(endpoint.connect(addr, identity.fingerprint()))
            .await
            .unwrap();
        // The endpoint must outlive the connection.
        std::mem::forget(endpoint);
        let (r, ctl) = within(join_as(&conn, None, name, minor, take_over)).await;
        (conn, r, ctl)
    }

    /// Waits until the tablet `name` is in session (and shown in the
    /// status).
    async fn in_session(host: &Host, name: &str) {
        until(|| host.status.borrow().tablets.iter().any(|t| t.name == name)).await;
    }

    /// The names of the tablets in session.
    fn names(host: &Host) -> Vec<String> {
        let mut names: Vec<String> = host.sessions().values().map(|e| e.name.clone()).collect();
        names.sort();
        names
    }

    /// The user of a second tablet taps the computer: the tablet takes it
    /// over, and the first tablet is told who did before its session ends.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_tablet_whose_user_asks_takes_the_computer_over() {
        let (host, identity, addr, _) = running_host().await;
        let first = paired_as(&host, &identity, addr, "Pad").await;
        let second = paired_as(&host, &identity, addr, "iPad").await;
        let minor = ib_protocol::PROTOCOL_VERSION.minor;
        let (old, r, mut old_ctl) = connect_as(&identity, addr, &first, "Pad", minor, false).await;
        r.unwrap();
        in_session(&host, "Pad").await;

        let (_new, r, _ctl) = connect_as(&identity, addr, &second, "iPad", minor, true).await;
        r.unwrap();
        let by = wait_for(&mut old_ctl, |m| match m {
            ControlMessage::TakenOver { by } => Some(by),
            _ => None,
        })
        .await;
        assert_eq!(by, "iPad");
        within(old.closed()).await;
        in_session(&host, "iPad").await;
    }

    /// A connection the app makes on its own (waiting for the cable,
    /// reconnecting) is told at once who is in session, and the session
    /// goes on.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_automatic_connection_is_told_who_is_in_session() {
        let (host, identity, addr, _) = running_host().await;
        let first = paired_as(&host, &identity, addr, "Pad").await;
        let second = paired_as(&host, &identity, addr, "iPad").await;
        let minor = ib_protocol::PROTOCOL_VERSION.minor;
        let (old, r, _old_ctl) = connect_as(&identity, addr, &first, "Pad", minor, false).await;
        r.unwrap();
        in_session(&host, "Pad").await;

        let started = std::time::Instant::now();
        let (_new, r, _ctl) = connect_as(&identity, addr, &second, "iPad", minor, false).await;
        assert!(
            matches!(&r, Err(ib_session::SessionError::InUse { by }) if by == "Pad"),
            "{r:?}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "took {:?}",
            started.elapsed()
        );
        // The first tablet's session goes on.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(names(&host), ["Pad"]);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), old.closed())
                .await
                .is_err()
        );
    }

    /// Apps from before protocol 0.6 can't say whether their user asked:
    /// they are told Busy at once (so their reconnects never take the
    /// computer back), unless they pair with the code on screen.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_older_app_gets_busy_unless_it_pairs() {
        let (host, identity, addr, _) = running_host().await;
        let first = paired_as(&host, &identity, addr, "Pad").await;
        let second = paired_as(&host, &identity, addr, "Old pad").await;
        let minor = ib_protocol::PROTOCOL_VERSION.minor;
        let old_minor = ib_protocol::TAKE_OVER_MINOR - 1;
        let (_conn, r, mut ctl) = connect_as(&identity, addr, &first, "Pad", minor, false).await;
        r.unwrap();
        in_session(&host, "Pad").await;

        let (_old, r, _) = connect_as(&identity, addr, &second, "Old pad", old_minor, true).await;
        assert!(
            matches!(
                r,
                Err(ib_session::SessionError::Rejected(
                    ib_protocol::RejectReason::Busy
                ))
            ),
            "{r:?}"
        );
        assert_eq!(names(&host), ["Pad"]);

        // Scanning the code on screen is asking.
        let offer = host.open_pairing().await.unwrap();
        let endpoint = ib_transport::ClientEndpoint::new(second).unwrap();
        let conn = within(endpoint.connect(addr, identity.fingerprint()))
            .await
            .unwrap();
        let (r, _ctl) = within(join_as(
            &conn,
            Some(offer.secret),
            "Old pad",
            old_minor,
            false,
        ))
        .await;
        r.unwrap();
        let by = wait_for(&mut ctl, |m| match m {
            ControlMessage::TakenOver { by } => Some(by),
            _ => None,
        })
        .await;
        assert_eq!(by, "Old pad");
        in_session(&host, "Old pad").await;
    }

    /// An app from before protocol 0.6 that is taken over just sees its
    /// session end: it would stop reading at `TakenOver`.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_older_app_is_not_told_who_took_over() {
        let (host, identity, addr, _) = running_host().await;
        let first = paired_as(&host, &identity, addr, "Old pad").await;
        let second = paired_as(&host, &identity, addr, "iPad").await;
        let old_minor = ib_protocol::TAKE_OVER_MINOR - 1;
        let (old, r, mut old_ctl) =
            connect_as(&identity, addr, &first, "Old pad", old_minor, false).await;
        r.unwrap();
        in_session(&host, "Old pad").await;

        let minor = ib_protocol::PROTOCOL_VERSION.minor;
        let (_new, r, _ctl) = connect_as(&identity, addr, &second, "iPad", minor, true).await;
        r.unwrap();
        within(async {
            while let Ok(msg) = old_ctl.recv().await {
                assert!(
                    !matches!(msg, ControlMessage::TakenOver { .. }),
                    "an older app got TakenOver"
                );
            }
        })
        .await;
        within(old.closed()).await;
        in_session(&host, "iPad").await;
    }

    /// An authentication's place among its kind is given back however its
    /// task ends: a panic there must not leave the place taken for good
    /// (with one place for strangers, every pairing would be turned away).
    #[tokio::test]
    async fn an_authentication_gives_its_place_back_even_if_it_panics() {
        let taken = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let slot = Slot::take(&taken, 1).unwrap();
        assert!(Slot::take(&taken, 1).is_none(), "over the cap");
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(async move {
            let _slot = slot;
            panic!("authentication failed badly");
        });
        assert!(tasks.join_next().await.unwrap().is_err());
        assert_eq!(taken.load(std::sync::atomic::Ordering::Acquire), 0);
        assert!(Slot::take(&taken, 1).is_some());

        let slot = Slot::take(&taken, 1).unwrap();
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(async move {
            let _slot = slot;
            std::future::pending::<()>().await;
        });
        tasks.abort_all();
        assert!(tasks.join_next().await.unwrap().is_err());
        assert_eq!(
            taken.load(std::sync::atomic::Ordering::Acquire),
            0,
            "cancelled"
        );
    }

    /// Peers that connect while the pairing store is busy can't be told
    /// apart: only a couple of them authenticate at once, so strangers
    /// don't get around the cap on unpaired peers that way.
    #[tokio::test(flavor = "multi_thread")]
    async fn peers_arriving_while_the_store_is_busy_are_capped() {
        let (host, identity, addr, _) = running_host().await;
        let busy = host.store.lock().await;
        let mut peers = Vec::new();
        for _ in 0..=MAX_UNKNOWN_AUTHENTICATING {
            let endpoint =
                ib_transport::ClientEndpoint::new(Identity::generate().unwrap()).unwrap();
            let conn = within(endpoint.connect(addr, identity.fingerprint()))
                .await
                .unwrap();
            std::mem::forget(endpoint);
            peers.push(conn);
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        // The one over the cap is closed at once, the others only at the
        // handshake deadline (compared, not timed: a loaded machine
        // mustn't fail this).
        let last = peers.pop().unwrap();
        let over_the_cap_first = within(async {
            tokio::select! {
                () = last.closed() => true,
                () = peers[0].closed() => false,
            }
        })
        .await;
        assert!(
            over_the_cap_first,
            "one more peer is closed as busy at once"
        );
        drop(busy);
        for conn in peers {
            within(conn.closed()).await;
        }
    }

    /// A peer that isn't paired can't take the computer over, however much
    /// it asks.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stranger_cannot_take_over() {
        let (host, identity, addr, _) = running_host().await;
        let first = paired_as(&host, &identity, addr, "Pad").await;
        let minor = ib_protocol::PROTOCOL_VERSION.minor;
        let (old, r, _old_ctl) = connect_as(&identity, addr, &first, "Pad", minor, false).await;
        r.unwrap();
        in_session(&host, "Pad").await;

        let stranger = Identity::generate().unwrap();
        let (_conn, r, _) = connect_as(&identity, addr, &stranger, "Stranger", minor, true).await;
        assert!(
            matches!(
                r,
                Err(ib_session::SessionError::Rejected(
                    ib_protocol::RejectReason::NotPaired
                ))
            ),
            "{r:?}"
        );
        assert_eq!(names(&host), ["Pad"]);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), old.closed())
                .await
                .is_err()
        );
    }

    /// A pen sink whose events the test reads.
    #[derive(Clone, Default)]
    struct Recording(Arc<std::sync::Mutex<ib_inject::FakePenSink>>);

    impl Recording {
        fn pressures(&self) -> Vec<f32> {
            let sink = self.0.lock().unwrap();
            sink.events.iter().map(|(s, _)| s.pressure).collect()
        }
    }

    impl ib_inject::PenSink for Recording {
        fn name(&self) -> &'static str {
            "recording"
        }
        fn features(&self) -> PenFeatures {
            ib_inject::FakePenSink::default().features()
        }
        fn emit(
            &mut self,
            sample: &ib_protocol::PenSample,
            at: ib_geometry::DesktopPoint,
        ) -> Result<(), ib_inject::InjectError> {
            self.0.lock().unwrap().emit(sample, at)
        }
        fn set_display(&mut self, id: u64, bounds: Region) {
            self.0.lock().unwrap().set_display(id, bounds);
        }
        fn release(&mut self) -> Result<(), ib_inject::InjectError> {
            self.0.lock().unwrap().release()
        }
    }

    /// A fake screen that changes a few times and then stays still. Its
    /// frames are no larger than the tablets' picture in these tests: big
    /// frames, scaled down in a debug build, would cost seconds of CPU per
    /// frame and starve the other tests running alongside.
    fn fake_screen() -> Box<dyn ib_capture::ScreenSource> {
        Box::new(ib_capture::FakeScreenSource::still_after(3).frames_within(320, 200))
    }

    /// A host that runs up to `max` sessions at once, with screen
    /// streaming from a fake screen and the real pen thread (its arbiter)
    /// injecting into a [`Recording`].
    fn several_host(max: usize) -> (Arc<Host>, Identity, SocketAddr, Recording) {
        several_host_capturing(max, Arc::new(|_| Ok(fake_screen())))
    }

    /// [`several_host`] capturing through `capture`.
    fn several_host_capturing(
        max: usize,
        capture: CaptureFactory,
    ) -> (Arc<Host>, Identity, SocketAddr, Recording) {
        let identity = Identity::generate().unwrap();
        let region = Region {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let config = HostConfig {
            host_name: "Host".into(),
            bind: "127.0.0.1:0".parse().unwrap(),
            region,
            pen_features: PenFeatures::default(),
            keyboard: false,
            touch: false,
            video: true,
            max_sessions: max,
        };
        let sink = Recording::default();
        let injected = sink.clone();
        let (pen, _thread) = crate::pen_thread::spawn(
            Box::new(move || Ok(Box::new(injected) as Box<dyn ib_inject::PenSink>)),
            region,
            None,
            crate::Problems::default(),
        )
        .unwrap();
        let host = Host::new(identity.clone(), config, PairingStore::in_memory(), pen).unwrap();
        host.use_capture(capture);
        let addr = host.local_addr().unwrap();
        tokio::spawn(host.clone().run(|_| {}));
        (host, identity, addr, sink)
    }

    /// `tablet` connects as `name` on its own (it doesn't take over), with
    /// an app that shows the screen in a small picture.
    async fn connect_with_video(
        identity: &Identity,
        addr: SocketAddr,
        tablet: &Identity,
        name: &str,
    ) -> (Connection, ib_transport::Control) {
        let minor = ib_protocol::PROTOCOL_VERSION.minor;
        connect_with_video_at(identity, addr, tablet, name, minor).await
    }

    /// [`connect_with_video`] with an app of protocol 0.`minor`.
    async fn connect_with_video_at(
        identity: &Identity,
        addr: SocketAddr,
        tablet: &Identity,
        name: &str,
        minor: u16,
    ) -> (Connection, ib_transport::Control) {
        let endpoint = ib_transport::ClientEndpoint::new(tablet.clone()).unwrap();
        let conn = within(endpoint.connect(addr, identity.fingerprint()))
            .await
            .unwrap();
        std::mem::forget(endpoint);
        let mut ctl = conn.open_control().await.unwrap();
        let hello = ib_protocol::ClientHello {
            version: ib_protocol::ProtocolVersion {
                minor,
                ..ib_protocol::PROTOCOL_VERSION
            },
            device_name: name.into(),
            caps: Capabilities {
                video_codecs: vec![VideoCodec::H264],
                max_width: 320,
                max_height: 200,
                max_fps: 60,
                pen: PenFeatures::default(),
            },
            screen_width: 1920,
            screen_height: 1200,
        };
        within(ib_session::client_handshake(&mut ctl, hello, None, false))
            .await
            .unwrap();
        (conn, ctl)
    }

    /// One pen batch of a sample at `x` (left or right of the picture),
    /// touching with `pressure` or out of range.
    fn pen_batch(seq: u32, t_us: u64, x: f32, pressure: Option<f32>) -> ib_protocol::PenBatch {
        ib_protocol::PenBatch {
            seq,
            samples: vec![ib_protocol::PenSample {
                t_us,
                x,
                y: 0.5,
                pressure: pressure.unwrap_or(0.0),
                state: if pressure.is_some() {
                    PenState::Contact
                } else {
                    PenState::OutOfRange
                },
                ..ib_protocol::PenSample::default()
            }],
        }
    }

    /// With "Several tablets at once" on, a second tablet starts its session
    /// beside the first instead of being asked to take over: both are in
    /// the status, both get a picture, and the pen of each draws in turn
    /// through the pen thread's arbiter.
    #[tokio::test(flavor = "multi_thread")]
    async fn two_tablets_are_in_session_at_once_with_the_setting_on() {
        let (host, identity, addr, sink) = several_host(2);
        let a = paired_as(&host, &identity, addr, "Pad A").await;
        let b = paired_as(&host, &identity, addr, "Pad B").await;
        let (conn_a, _ctl_a) = connect_with_video(&identity, addr, &a, "Pad A").await;
        in_session(&host, "Pad A").await;
        let (conn_b, _ctl_b) = connect_with_video(&identity, addr, &b, "Pad B").await;
        in_session(&host, "Pad B").await;
        let listed: Vec<String> = host
            .status()
            .borrow()
            .tablets
            .iter()
            .map(|t| t.name.clone())
            .collect();
        assert_eq!(listed, ["Pad A", "Pad B"], "in the order they came");

        for conn in [&conn_a, &conn_b] {
            let mut video = within(conn.accept_video()).await.unwrap();
            let first = within(video.recv()).await.unwrap();
            assert_eq!(first.kind, ib_protocol::FrameKind::Key);
        }

        // A draws a stroke and lifts its pen; then B draws. Their clocks
        // are hours apart, as two tablets' are.
        conn_a
            .pen()
            .send(&pen_batch(1, 1_000, 0.25, Some(0.3)))
            .unwrap();
        conn_a.pen().send(&pen_batch(2, 2_000, 0.25, None)).unwrap();
        until(|| sink.pressures().contains(&0.3)).await;
        conn_b
            .pen()
            .send(&pen_batch(1, 7_200_000_000, 0.75, Some(0.7)))
            .unwrap();
        until(|| sink.pressures().contains(&0.7)).await;
        // Both sessions go on.
        assert_eq!(names(&host), ["Pad A", "Pad B"]);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), conn_a.closed())
                .await
                .is_err()
        );
    }

    /// A small fake screen that changes every 10 ms.
    struct BusyScreen(ib_capture::FakeScreenSource);

    impl ib_capture::ScreenSource for BusyScreen {
        fn name(&self) -> &'static str {
            "busy fake"
        }

        fn displays(&self) -> Result<Vec<ib_capture::Display>, ib_capture::CaptureError> {
            self.0.displays()
        }

        fn start(&mut self, region: Region) -> Result<(), ib_capture::CaptureError> {
            self.0.start(region)
        }

        fn next_frame(
            &mut self,
            timeout: std::time::Duration,
        ) -> Result<Option<ib_capture::Frame>, ib_capture::CaptureError> {
            std::thread::sleep(timeout.min(std::time::Duration::from_millis(10)));
            self.0.next_frame(std::time::Duration::ZERO)
        }
    }

    /// One pen batch of a sample hovering at `x`.
    fn hover_batch(seq: u32, t_us: u64, x: f32) -> ib_protocol::PenBatch {
        ib_protocol::PenBatch {
            seq,
            samples: vec![ib_protocol::PenSample {
                t_us,
                x,
                y: 0.5,
                state: PenState::Hover,
                ..ib_protocol::PenSample::default()
            }],
        }
    }

    /// When the frames of a session's picture were encoded, on the
    /// host's clock, as they arrive.
    fn encode_times(mut video: ib_transport::VideoReceiver) -> Arc<std::sync::Mutex<Vec<u64>>> {
        let times = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&times);
        tokio::spawn(async move {
            while let Ok(chunk) = video.recv().await {
                seen.lock().unwrap().push(chunk.encode_done_t_us);
            }
        });
        times
    }

    /// The shortest gap between the frames encoded from `from_us` to
    /// `to_us`, and how many there were.
    fn shortest_gap(times: &std::sync::Mutex<Vec<u64>>, from_us: u64, to_us: u64) -> (u64, usize) {
        let times = times.lock().unwrap();
        let within: Vec<u64> = times
            .iter()
            .copied()
            .filter(|t| (from_us..to_us).contains(t))
            .collect();
        let shortest = within.windows(2).map(|w| w[1] - w[0]).min();
        (shortest.unwrap_or(u64::MAX), within.len())
    }

    /// A tablet whose pen rests streams at 30 frames a second while the
    /// other tablet's pen is in use, and at the full rate again from its
    /// first hover. Alone it is never held back (ADR-0014, decision 8).
    #[tokio::test(flavor = "multi_thread")]
    async fn an_idle_tablet_streams_at_30_fps_while_the_other_draws() {
        let ms = |n: u64| std::time::Duration::from_millis(n);
        let busy: CaptureFactory = Arc::new(|_| {
            Ok(Box::new(BusyScreen(
                ib_capture::FakeScreenSource::default().frames_within(320, 200),
            )))
        });
        let (host, identity, addr, _sink) = several_host_capturing(2, busy);
        host.set_idle_after(ms(1_000));
        let a = paired_as(&host, &identity, addr, "Pad A").await;
        let b = paired_as(&host, &identity, addr, "Pad B").await;
        let (conn_a, _ctl_a) = connect_with_video(&identity, addr, &a, "Pad A").await;
        in_session(&host, "Pad A").await;
        let times = encode_times(within(conn_a.accept_video()).await.unwrap());
        // 30 fps: at least this far apart (a tenth less, for rounding).
        let capped = 1_000_000 / u64::from(crate::idle::IDLE_FPS) * 9 / 10;

        // Alone, its pen rests for longer than the idle time: every frame.
        // Two frames closer than the cap prove it; the windows are long
        // enough for a busy CI machine, which streams slower than the cap
        // at times (macOS: 8 frames, 30 ms apart at least, in 0.4 s).
        let start = crate::clock::now_us();
        tokio::time::sleep(ms(2_200)).await;
        let (gap, frames) = shortest_gap(&times, start + 1_100_000, crate::clock::now_us());
        assert!(
            gap < capped,
            "alone: {gap} µs apart at least, {frames} frames"
        );

        // The other tablet's pen hovers on and on.
        let (conn_b, _ctl_b) = connect_with_video(&identity, addr, &b, "Pad B").await;
        in_session(&host, "Pad B").await;
        let pen_b = conn_b.pen();
        let hovering = tokio::spawn(async move {
            for seq in 1..=u32::MAX {
                let _ = pen_b.send(&hover_batch(seq, u64::from(seq) * 20_000, 0.75));
                tokio::time::sleep(ms(20)).await;
            }
        });
        // A has rested for longer than the idle time, so it is idle as soon
        // as B's first hover is noted (A's pen wasn't used). Every frame
        // whose wait is decided after that is held back. The one frame that
        // may already be on its way follows a frame encoded before `from`.
        until(|| host.pen_activity.used_yet()).await;
        let from = crate::clock::now_us();
        tokio::time::sleep(ms(600)).await;
        let (gap, frames) = shortest_gap(&times, from, crate::clock::now_us());
        assert!(
            gap >= capped && frames >= 5,
            "idle: {gap} µs apart at least, {frames} frames"
        );

        // Its own pen hovers once: every frame again.
        // A few batches, as one datagram may be lost.
        let from = crate::clock::now_us();
        for seq in 1..=3 {
            conn_a
                .pen()
                .send(&hover_batch(seq, u64::from(seq) * 1_000, 0.25))
                .unwrap();
            tokio::time::sleep(ms(20)).await;
        }
        tokio::time::sleep(ms(1_100)).await;
        let (gap, frames) = shortest_gap(&times, from, crate::clock::now_us());
        assert!(
            gap < capped,
            "after its hover: {gap} µs apart at least, {frames} frames"
        );
        hovering.abort();
    }

    /// The `PenElsewhere` messages the tablet on `ctl` gets within `wait`,
    /// skipping the others.
    async fn pen_elsewhere_within(
        ctl: &mut ib_transport::Control,
        wait: std::time::Duration,
    ) -> Vec<bool> {
        let mut told = Vec::new();
        let deadline = tokio::time::Instant::now() + wait;
        while let Ok(Ok(msg)) = tokio::time::timeout_at(deadline, ctl.recv()).await {
            if let ControlMessage::PenElsewhere { elsewhere } = msg {
                told.push(elsewhere);
            }
        }
        told
    }

    /// The next `PenElsewhere` message the tablet on `ctl` gets.
    async fn next_pen_elsewhere(ctl: &mut ib_transport::Control) -> bool {
        within(async {
            loop {
                if let ControlMessage::PenElsewhere { elsewhere } = ctl.recv().await.unwrap() {
                    return elsewhere;
                }
            }
        })
        .await
    }

    /// The tablets of protocol 0.7 hear when the pen moves to another
    /// tablet and back, an older app hears nothing, and the tablet drawing
    /// isn't told anything while it keeps the pen.
    #[tokio::test(flavor = "multi_thread")]
    async fn tablets_are_told_when_the_pen_is_on_another_tablet() {
        let (host, identity, addr, sink) = several_host(3);
        let a = paired_as(&host, &identity, addr, "Pad A").await;
        let b = paired_as(&host, &identity, addr, "Pad B").await;
        let old = paired_as(&host, &identity, addr, "Old pad").await;
        let (conn_a, mut ctl_a) = connect_with_video(&identity, addr, &a, "Pad A").await;
        in_session(&host, "Pad A").await;
        let (conn_b, mut ctl_b) = connect_with_video(&identity, addr, &b, "Pad B").await;
        in_session(&host, "Pad B").await;
        let old_minor = ib_protocol::PEN_ELSEWHERE_MINOR - 1;
        let (_conn_old, mut ctl_old) =
            connect_with_video_at(&identity, addr, &old, "Old pad", old_minor).await;
        in_session(&host, "Old pad").await;

        // A takes the free pen and draws a stroke.
        for (seq, t_us) in [(1, 1_000), (2, 2_000)] {
            conn_a
                .pen()
                .send(&pen_batch(seq, t_us, 0.25, Some(0.3)))
                .unwrap();
        }
        conn_a.pen().send(&pen_batch(3, 3_000, 0.25, None)).unwrap();
        until(|| sink.pressures().contains(&0.3)).await;
        assert!(next_pen_elsewhere(&mut ctl_b).await, "B: the pen is on A");

        // B's pen takes it.
        conn_b
            .pen()
            .send(&pen_batch(1, 7_200_000_000, 0.75, Some(0.7)))
            .unwrap();
        until(|| sink.pressures().contains(&0.7)).await;
        assert!(!next_pen_elsewhere(&mut ctl_b).await, "B has the pen again");
        assert!(next_pen_elsewhere(&mut ctl_a).await, "A: the pen is on B");

        let quiet = std::time::Duration::from_millis(300);
        let more = pen_elsewhere_within(&mut ctl_a, quiet).await;
        assert!(
            more.is_empty(),
            "once per hand-over, not per sample: {more:?}"
        );
        let old = pen_elsewhere_within(&mut ctl_old, quiet).await;
        assert!(
            old.is_empty(),
            "an app before 0.7 is never sent it: {old:?}"
        );
    }

    /// The size of [`SmallScreen`]'s frames.
    const SMALL_SCREEN: (u32, u32) = (300, 200);

    /// A fake screen whose frames have [`SMALL_SCREEN`]'s size whatever
    /// region it captures, as a backend that scales for the encoder
    /// delivers them: keeps the loopback test's frames small.
    struct SmallScreen(ib_capture::FakeScreenSource);

    impl ib_capture::ScreenSource for SmallScreen {
        fn name(&self) -> &'static str {
            "small fake"
        }

        fn displays(&self) -> Result<Vec<ib_capture::Display>, ib_capture::CaptureError> {
            self.0.displays()
        }

        fn start(&mut self, _region: Region) -> Result<(), ib_capture::CaptureError> {
            self.0.start(Region {
                x: 0,
                y: 0,
                width: SMALL_SCREEN.0,
                height: SMALL_SCREEN.1,
            })
        }

        fn next_frame(
            &mut self,
            timeout: std::time::Duration,
        ) -> Result<Option<ib_capture::Frame>, ib_capture::CaptureError> {
            self.0.next_frame(timeout)
        }
    }

    /// End to end over loopback: a fake screen, the real software encoder
    /// (openh264) and transport (QUIC with TLS), and a tablet that decodes
    /// every chunk it gets with its own decoder. The tablet's pen sample
    /// then reaches the pen sink where it touched the display.
    #[tokio::test(flavor = "multi_thread")]
    async fn loopback_frames_decode_on_the_tablet_and_its_pen_reaches_the_sink() {
        use openh264::formats::YUVSource;

        let identity = Identity::generate().unwrap();
        // The fake display model's main display (3000x2000 at 0,0).
        let display = Region {
            x: 0,
            y: 0,
            width: 3000,
            height: 2000,
        };
        let config = HostConfig {
            host_name: "Host".into(),
            bind: "127.0.0.1:0".parse().unwrap(),
            region: display,
            pen_features: PenFeatures::default(),
            keyboard: false,
            touch: false,
            video: true,
            max_sessions: 1,
        };
        let sink = Recording::default();
        let injected = sink.clone();
        let (pen, _thread) = crate::pen_thread::spawn(
            Box::new(move || Ok(Box::new(injected) as Box<dyn ib_inject::PenSink>)),
            display,
            None,
            crate::Problems::default(),
        )
        .unwrap();
        let host = Host::new(identity.clone(), config, PairingStore::in_memory(), pen).unwrap();
        host.use_displays(crate::displays::tests::fake(&[]).0);
        host.use_capture(Arc::new(|_| {
            Ok(
                Box::new(SmallScreen(ib_capture::FakeScreenSource::still_after(5)))
                    as Box<dyn ib_capture::ScreenSource>,
            )
        }));
        let addr = host.local_addr().unwrap();
        tokio::spawn(host.clone().run(|_| {}));

        let tablet = paired_as(&host, &identity, addr, "Pad").await;
        let endpoint = ib_transport::ClientEndpoint::new(tablet).unwrap();
        let conn = within(endpoint.connect(addr, identity.fingerprint()))
            .await
            .unwrap();
        let mut ctl = conn.open_control().await.unwrap();
        // A tablet shaped like the display: it shows all of it.
        let hello = ib_protocol::ClientHello {
            version: ib_protocol::PROTOCOL_VERSION,
            device_name: "Pad".into(),
            caps: Capabilities {
                video_codecs: vec![VideoCodec::H264],
                max_width: SMALL_SCREEN.0,
                max_height: SMALL_SCREEN.1,
                max_fps: 60,
                pen: PenFeatures::default(),
            },
            screen_width: 1500,
            screen_height: 1000,
        };
        let host_hello = within(ib_session::client_handshake(&mut ctl, hello, None, false))
            .await
            .unwrap();
        assert_eq!(host_hello.codec, Some(VideoCodec::H264));

        let mut video = within(conn.accept_video()).await.unwrap();
        let mut decoder = openh264::decoder::Decoder::new().unwrap();
        for i in 0..4 {
            let chunk = within(video.recv()).await.unwrap();
            if i == 0 {
                assert_eq!(chunk.kind, ib_protocol::FrameKind::Key, "keyframe first");
            }
            assert_eq!((chunk.width, chunk.height), SMALL_SCREEN, "chunk {i}");
            let picture = decoder
                .decode(&chunk.payload)
                .unwrap_or_else(|e| panic!("chunk {i} doesn't decode: {e}"))
                .unwrap_or_else(|| panic!("chunk {i} gave no picture"));
            let (width, height) = picture.dimensions();
            assert_eq!((width as u32, height as u32), SMALL_SCREEN, "picture {i}");
        }

        conn.pen()
            .send(&pen_batch(1, 1_000, 0.25, Some(0.6)))
            .unwrap();
        until(|| sink.pressures().contains(&0.6)).await;
        let (sample, at) = sink
            .0
            .lock()
            .unwrap()
            .events
            .iter()
            .find(|(s, _)| s.state == PenState::Contact)
            .copied()
            .unwrap();
        assert!((sample.pressure - 0.6).abs() < 1e-6, "{sample:?}");
        assert!(
            (at.x - 750.0).abs() < 1.0 && (at.y - 1000.0).abs() < 1.0,
            "a quarter across, half down the display: {at:?}"
        );
        conn.close("done");
    }

    /// With two tablets, one session's capture that works doesn't hide the
    /// other's that failed: the status lists the problem until the session
    /// that has it ends.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_capture_problem_stays_until_its_own_session_ends() {
        let opened = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = opened.clone();
        let (host, identity, addr, _sink) = several_host_capturing(
            2,
            Arc::new(move |_| {
                // The first capture (A's) fails, the others work.
                Ok(
                    if count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                        Box::new(ib_capture::FakeScreenSource::unavailable(
                            "no display connected",
                        )) as Box<dyn ib_capture::ScreenSource>
                    } else {
                        fake_screen()
                    },
                )
            }),
        );
        let has_capture_problem = || host.problems().has(crate::ProblemKind::ScreenCapture);
        let a = paired_as(&host, &identity, addr, "Pad A").await;
        let b = paired_as(&host, &identity, addr, "Pad B").await;
        let (conn_a, _ctl_a) = connect_with_video(&identity, addr, &a, "Pad A").await;
        in_session(&host, "Pad A").await;
        until(has_capture_problem).await;

        let (conn_b, _ctl_b) = connect_with_video(&identity, addr, &b, "Pad B").await;
        in_session(&host, "Pad B").await;
        let mut video = within(conn_b.accept_video()).await.unwrap();
        within(video.recv()).await.unwrap();
        assert!(
            has_capture_problem(),
            "B's picture doesn't hide A's failure"
        );

        conn_a.close("done");
        until(|| names(&host) == ["Pad B"]).await;
        until(|| !has_capture_problem()).await;
        assert_eq!(host.status().borrow().problems, []);
    }

    /// A session that waits for something slow (here its capture, which
    /// takes long to open) holds up neither the accept loop nor the other
    /// sessions: another tablet connects meanwhile and its control stream
    /// answers at once.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_that_waits_holds_up_no_other() {
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let wait = std::sync::Mutex::new(Some(wait));
        let waiting = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let entered = Arc::clone(&waiting);
        // The first capture opened waits until released.
        let (host, identity, addr, _) = several_host_capturing(
            2,
            Arc::new(move |_| {
                let first = wait.lock().unwrap().take();
                if let Some(wait) = first {
                    entered.store(true, std::sync::atomic::Ordering::SeqCst);
                    let _ = wait.recv_timeout(TEST_TIMEOUT);
                }
                Ok(fake_screen())
            }),
        );
        let a = paired_as(&host, &identity, addr, "Pad A").await;
        let b = paired_as(&host, &identity, addr, "Pad B").await;
        let (conn_a, _ctl_a) = connect_with_video(&identity, addr, &a, "Pad A").await;
        until(|| waiting.load(std::sync::atomic::Ordering::SeqCst)).await;

        let (_conn_b, mut ctl_b) = connect_with_video(&identity, addr, &b, "Pad B").await;
        ctl_b
            .send(&ControlMessage::Ping { t0_us: 7 })
            .await
            .unwrap();
        let t0 = wait_for(&mut ctl_b, |m| match m {
            ControlMessage::Pong { t0_us, .. } => Some(t0_us),
            _ => None,
        })
        .await;
        assert_eq!(t0, 7);
        assert_eq!(names(&host), ["Pad A", "Pad B"]);

        // A goes on once its capture is open.
        release.send(()).unwrap();
        let mut video = within(conn_a.accept_video()).await.unwrap();
        let first = within(video.recv()).await.unwrap();
        assert_eq!(first.kind, ib_protocol::FrameKind::Key);
    }

    /// When the host is full, a tablet whose user asks for the computer
    /// takes over the session whose pen was used longest ago; a connection
    /// an app makes on its own is told that tablet's name.
    #[tokio::test(flavor = "multi_thread")]
    async fn one_more_tablet_takes_over_the_pen_used_longest_ago() {
        let (host, identity, addr, _) = running_host_of(2).await;
        let minor = ib_protocol::PROTOCOL_VERSION.minor;
        let mut tablets = Vec::new();
        for name in ["Pad A", "Pad B", "Pad C", "Pad D"] {
            tablets.push(paired_as(&host, &identity, addr, name).await);
        }
        let (conn_a, r, mut ctl_a) =
            connect_as(&identity, addr, &tablets[0], "Pad A", minor, false).await;
        r.unwrap();
        in_session(&host, "Pad A").await;
        let (conn_b, r, _ctl_b) =
            connect_as(&identity, addr, &tablets[1], "Pad B", minor, false).await;
        r.unwrap();
        in_session(&host, "Pad B").await;

        // A started first and B drew first, but A drew last.
        let touched = |name: &str| {
            host.sessions()
                .values()
                .any(|e| e.name == name && e.last_pen.last().is_some())
        };
        conn_b
            .pen()
            .send(&pen_batch(1, 1_000, 0.5, Some(0.5)))
            .unwrap();
        until(|| touched("Pad B")).await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        conn_a
            .pen()
            .send(&pen_batch(1, 1_000, 0.5, Some(0.5)))
            .unwrap();
        until(|| touched("Pad A")).await;

        let (_conn_c, r, _ctl_c) =
            connect_as(&identity, addr, &tablets[2], "Pad C", minor, true).await;
        r.unwrap();
        within(conn_b.closed()).await;
        in_session(&host, "Pad C").await;
        assert_eq!(names(&host), ["Pad A", "Pad C"]);

        // C's pen hasn't been used: an automatic connection is told it is
        // the one it would take over from.
        let (_conn_d, r, _ctl_d) =
            connect_as(&identity, addr, &tablets[3], "Pad D", minor, false).await;
        assert!(
            matches!(&r, Err(ib_session::SessionError::InUse { by }) if by == "Pad C"),
            "{r:?}"
        );
        assert_eq!(names(&host), ["Pad A", "Pad C"]);
        // A was never told it was taken over.
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), async {
                loop {
                    if let ControlMessage::TakenOver { .. } = ctl_a.recv().await.unwrap() {
                        break;
                    }
                }
            })
            .await
            .is_err()
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), conn_a.closed())
                .await
                .is_err()
        );
    }

    /// The cable links are asked, while there is room for another session,
    /// for the paired tablets not in session, and for the one in session
    /// on Wi-Fi to move onto the cable.
    #[tokio::test(flavor = "multi_thread")]
    async fn with_room_the_cable_links_want_the_tablets_not_in_session() {
        use crate::links::Want;
        let (host, identity, addr, _) = running_host_of(2).await;
        let a = paired_as(&host, &identity, addr, "Pad A").await;
        let b = paired_as(&host, &identity, addr, "Pad B").await;
        let minor = ib_protocol::PROTOCOL_VERSION.minor;
        let (_conn, r, _ctl) = connect_as(&identity, addr, &a, "Pad A", minor, false).await;
        r.unwrap();
        in_session(&host, "Pad A").await;
        let want = host.cable_want().await;
        assert!(
            matches!(&want, Want::Busy { others, upgrade, sessions }
                if *others == [b.fingerprint()]
                    && *upgrade == [a.fingerprint()]
                    && sessions.len() == 1),
            "{want:?}"
        );
    }

    /// A tablet that chooses an entry its menu never had (the list changed
    /// under it, or a bad index) keeps its session.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_choice_outside_the_menu_sent_changes_nothing() {
        let (host, identity, addr, _) = running_host_of(2).await;
        let a = paired_as(&host, &identity, addr, "Pad A").await;
        let minor = ib_protocol::PROTOCOL_VERSION.minor;
        let (_conn, r, mut ctl) = connect_as(&identity, addr, &a, "Pad A", minor, false).await;
        r.unwrap();
        in_session(&host, "Pad A").await;
        ctl.send(&ControlMessage::SelectDisplay { index: 200 })
            .await
            .unwrap();
        ctl.send(&ControlMessage::Ping { t0_us: 7 }).await.unwrap();
        let t0 = wait_for(&mut ctl, |m| match m {
            ControlMessage::Pong { t0_us, .. } => Some(t0_us),
            _ => None,
        })
        .await;
        assert_eq!(t0, 7);
        assert_eq!(names(&host), ["Pad A"]);
    }

    /// The fake OS under [`fake_display_host`].
    struct FakeOs {
        /// The displays plugged in, to change them.
        plugged: crate::displays::tests::Live,
        /// Set: virtual displays are refused.
        refuse: crate::displays::tests::Refuse,
        /// Set: a reshaped virtual display gets a new id.
        renumber: crate::displays::tests::Renumber,
        /// Set: the next virtual display made waits.
        hold_create: crate::displays::tests::Hold,
        /// How many virtual displays it can have at once (0: one).
        screens: crate::displays::tests::Screens,
        /// While set, opening capture waits.
        hold_capture: Arc<std::sync::atomic::AtomicBool>,
        /// Set: the main display can't be captured.
        main_broken: Arc<std::sync::atomic::AtomicBool>,
        /// Set: capture opens, but doesn't start (a display the OS is
        /// still reconfiguring).
        start_broken: Arc<std::sync::atomic::AtomicBool>,
        /// How many times capture was opened.
        opened: Arc<std::sync::atomic::AtomicUsize>,
    }

    /// A host of up to `max` sessions on a fake display model (a main
    /// display of 3000x2000 and the real displays in `plugged`), streaming
    /// a fake screen.
    fn fake_display_host(
        max: usize,
        plugged: &[(u64, (u32, u32))],
    ) -> (Arc<Host>, Identity, SocketAddr, FakeOs) {
        let identity = Identity::generate().unwrap();
        let config = HostConfig {
            host_name: "Host".into(),
            bind: "127.0.0.1:0".parse().unwrap(),
            region: Region {
                x: 0,
                y: 0,
                width: 3000,
                height: 2000,
            },
            pen_features: PenFeatures::default(),
            keyboard: false,
            touch: true,
            video: true,
            max_sessions: max,
        };
        let (pen, pen_rx) = std::sync::mpsc::channel();
        std::mem::forget(pen_rx); // nobody reads the pen in these tests
        let host = Host::new(identity.clone(), config, PairingStore::in_memory(), pen).unwrap();
        let (displays, switches) = crate::displays::tests::fake(plugged);
        host.use_displays(displays);
        let hold_capture = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hold = hold_capture.clone();
        let main_broken = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let broken = main_broken.clone();
        let start_broken = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let wont_start = start_broken.clone();
        let opened = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let opens = opened.clone();
        host.use_capture(Arc::new(move |display| {
            opens.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            while hold.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            if display.is_none() && broken.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(ib_capture::CaptureError::Unavailable(
                    "no screen-sharing permission".into(),
                ));
            }
            if wont_start.load(std::sync::atomic::Ordering::SeqCst) {
                return Ok(Box::new(ib_capture::FakeScreenSource::unavailable(
                    "the display is being reconfigured",
                )));
            }
            Ok(fake_screen())
        }));
        let addr = host.local_addr().unwrap();
        tokio::spawn(host.clone().run(|_| {}));
        let os = FakeOs {
            plugged: switches.plugged,
            refuse: switches.refuse,
            renumber: switches.renumber,
            hold_create: switches.hold,
            screens: switches.screens,
            hold_capture,
            main_broken,
            start_broken,
            opened,
        };
        (host, identity, addr, os)
    }

    /// The display menu a tablet is sent, and which entry it shows.
    fn displays_msg(m: ControlMessage) -> Option<(Vec<ib_protocol::DisplayInfo>, u8)> {
        match m {
            ControlMessage::Displays { displays, current } => Some((displays, current)),
            _ => None,
        }
    }

    #[expect(clippy::needless_pass_by_value, reason = "the shape `wait_for` takes")]
    fn set_region_msg(m: ControlMessage) -> Option<Region> {
        match m {
            ControlMessage::SetRegion(r) => Some(r),
            _ => None,
        }
    }

    /// The first offer to become an extra screen in `menu`.
    fn extra_offer(menu: &[ib_protocol::DisplayInfo]) -> u8 {
        u8::try_from(menu.iter().position(|d| d.bounds.width == 0).unwrap()).unwrap()
    }

    /// A tablet's choice points into the menu it was sent, even after the
    /// displays changed under it (one was unplugged, and nothing told the
    /// tablet yet): it gets the display it chose, by its id.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_choice_is_resolved_against_the_menu_sent() {
        let (host, identity, addr, os) =
            fake_display_host(2, &[(3, (1280, 1024)), (2, (1920, 1080))]);
        let a = paired_as(&host, &identity, addr, "Pad A").await;
        let (_conn, mut ctl) = connect_with_video(&identity, addr, &a, "Pad A").await;
        let (menu, current) = wait_for(&mut ctl, displays_msg).await;
        assert_eq!(current, 0);
        assert_eq!(menu[2].bounds.width, 1920, "{menu:?}");

        os.plugged.lock().unwrap().retain(|d| d.0 != 3);
        ctl.send(&ControlMessage::SelectDisplay { index: 2 })
            .await
            .unwrap();
        let (menu, current) = wait_for(&mut ctl, displays_msg).await;
        let shown = &menu[usize::from(current)];
        assert_eq!(
            (shown.bounds.width, shown.bounds.height),
            (1920, 1080),
            "{menu:?}"
        );
        let region = wait_for(&mut ctl, set_region_msg).await;
        assert!(region.width <= 1920 && region.height <= 1080, "{region:?}");
        assert_eq!(names(&host), ["Pad A"]);
        let status = host.status().borrow().tablets[0].clone();
        assert_eq!(status.display.as_deref(), Some(shown.name.as_str()));
        assert!(!status.keyboard, "this host can't type");
    }

    /// A tablet's message that arrives in two parts, with the displays
    /// changing in between, is still read whole: the session follows the
    /// displays, then answers the message.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_message_split_by_a_display_change_is_read_whole() {
        let (host, identity, addr, os) = fake_display_host(2, &[(2, (1920, 1080))]);
        let a = paired_as(&host, &identity, addr, "Pad A").await;
        let (_conn, mut ctl) = connect_with_video(&identity, addr, &a, "Pad A").await;
        let (menu, _) = wait_for(&mut ctl, displays_msg).await;
        let body = ib_protocol::encode(&ControlMessage::Ping { t0_us: 7 }).unwrap();
        let mut frame = u32::try_from(body.len()).unwrap().to_be_bytes().to_vec();
        frame.extend_from_slice(&body);
        ctl.send_raw(&frame[..3]).await.unwrap();
        // The host reads the first part before the displays change.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        os.plugged.lock().unwrap().clear();
        host.displays_changed(ib_transport::Fingerprint([0; 32]));
        let fewer = |m| displays_msg(m).filter(|(d, _)| d.len() < menu.len());
        wait_for(&mut ctl, fewer).await;

        ctl.send_raw(&frame[3..]).await.unwrap();
        let t0 = wait_for(&mut ctl, |m| match m {
            ControlMessage::Pong { t0_us, .. } => Some(t0_us),
            _ => None,
        })
        .await;
        assert_eq!(t0, 7);
        assert_eq!(names(&host), ["Pad A"]);
    }

    /// With several tablets, one that takes the extra screen from the
    /// other moves the other to the main display: its session goes on
    /// there, with a new display list and region.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_tablet_whose_extra_screen_is_taken_moves_to_the_main_display() {
        let (host, identity, addr, _) = fake_display_host(2, &[]);
        let a = paired_as(&host, &identity, addr, "Pad A").await;
        let b = paired_as(&host, &identity, addr, "Pad B").await;
        let (conn_a, mut ctl_a) = connect_with_video(&identity, addr, &a, "Pad A").await;
        let (menu, _) = wait_for(&mut ctl_a, displays_msg).await;
        ctl_a
            .send(&ControlMessage::SelectDisplay {
                index: extra_offer(&menu),
            })
            .await
            .unwrap();
        let (menu, current) = wait_for(&mut ctl_a, displays_msg).await;
        assert_eq!(menu[usize::from(current)].name, crate::platform::EXTRA_NAME);

        let (_conn_b, mut ctl_b) = connect_with_video(&identity, addr, &b, "Pad B").await;
        let (menu, _) = wait_for(&mut ctl_b, displays_msg).await;
        assert!(menu.iter().all(|d| d.name != crate::platform::EXTRA_NAME));
        ctl_b
            .send(&ControlMessage::SelectDisplay {
                index: extra_offer(&menu),
            })
            .await
            .unwrap();
        let (menu, current) = wait_for(&mut ctl_b, displays_msg).await;
        assert_eq!(menu[usize::from(current)].name, crate::platform::EXTRA_NAME);

        // A is told it shows the main display now, and stays in session.
        let (menu, current) = wait_for(&mut ctl_a, displays_msg).await;
        assert_eq!(current, 0, "{menu:?}");
        assert!(menu.iter().all(|d| d.name != crate::platform::EXTRA_NAME));
        let region = wait_for(&mut ctl_a, set_region_msg).await;
        assert!(region.width <= 3000 && region.height <= 2000, "{region:?}");
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), conn_a.closed())
                .await
                .is_err()
        );
        assert_eq!(names(&host), ["Pad A", "Pad B"]);
    }

    /// A tablet whose extra screen is taken is told at once, not after
    /// the taker's capture has opened (held here).
    #[tokio::test(flavor = "multi_thread")]
    async fn the_tablet_losing_the_extra_screen_is_told_before_the_taker_captures() {
        let (host, identity, addr, os) = fake_display_host(2, &[]);
        let a = paired_as(&host, &identity, addr, "Pad A").await;
        let b = paired_as(&host, &identity, addr, "Pad B").await;
        let (_conn_a, mut ctl_a) = connect_with_video(&identity, addr, &a, "Pad A").await;
        let (menu, _) = wait_for(&mut ctl_a, displays_msg).await;
        ctl_a
            .send(&ControlMessage::SelectDisplay {
                index: extra_offer(&menu),
            })
            .await
            .unwrap();
        let (menu, current) = wait_for(&mut ctl_a, displays_msg).await;
        assert_eq!(menu[usize::from(current)].name, crate::platform::EXTRA_NAME);

        let (_conn_b, mut ctl_b) = connect_with_video(&identity, addr, &b, "Pad B").await;
        let (menu, _) = wait_for(&mut ctl_b, displays_msg).await;
        // B's capture is open (touch is set up after it): the next waits.
        assert!(wait_for(&mut ctl_b, touch_msg).await);
        os.hold_capture
            .store(true, std::sync::atomic::Ordering::SeqCst);
        ctl_b
            .send(&ControlMessage::SelectDisplay {
                index: extra_offer(&menu),
            })
            .await
            .unwrap();
        let (menu, current) = wait_for(&mut ctl_a, displays_msg).await;
        assert_eq!(current, 0, "{menu:?}");
        os.hold_capture
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let (menu, current) = wait_for(&mut ctl_b, displays_msg).await;
        assert_eq!(menu[usize::from(current)].name, crate::platform::EXTRA_NAME);
    }

    /// B asks for A's extra screen as the other kind and the OS takes its
    /// time to make it (GNOME's dialog): A is told once its screen is gone,
    /// not after B's is made.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_tablet_losing_the_extra_screen_is_told_before_a_new_one_is_made() {
        let (host, identity, addr, os) = fake_display_host(2, &[]);
        let a = paired_as(&host, &identity, addr, "Pad A").await;
        let b = paired_as(&host, &identity, addr, "Pad B").await;
        let (_conn_a, mut ctl_a) = connect_with_video(&identity, addr, &a, "Pad A").await;
        let (menu, _) = wait_for(&mut ctl_a, displays_msg).await;
        let fill = menu.iter().position(|d| d.name.contains("fill")).unwrap();
        ctl_a
            .send(&ControlMessage::SelectDisplay {
                index: u8::try_from(fill).unwrap(),
            })
            .await
            .unwrap();
        let (menu, current) = wait_for(&mut ctl_a, displays_msg).await;
        assert_eq!(menu[usize::from(current)].name, crate::platform::EXTRA_NAME);

        let (_conn_b, mut ctl_b) = connect_with_video(&identity, addr, &b, "Pad B").await;
        let (menu, _) = wait_for(&mut ctl_b, displays_msg).await;
        let sharp = menu
            .iter()
            .position(|d| d.name.contains("sharpest"))
            .unwrap();
        let (asked_tx, _asked) = std::sync::mpsc::channel();
        let (answer, answer_rx) = std::sync::mpsc::channel();
        *os.hold_create.lock().unwrap() = Some((asked_tx, answer_rx));
        ctl_b
            .send(&ControlMessage::SelectDisplay {
                index: u8::try_from(sharp).unwrap(),
            })
            .await
            .unwrap();
        let (menu, current) = wait_for(&mut ctl_a, displays_msg).await;
        assert_eq!(current, 0, "{menu:?}");
        assert!(menu.iter().all(|d| d.name != crate::platform::EXTRA_NAME));

        answer.send(()).unwrap();
        let (menu, current) = wait_for(&mut ctl_b, displays_msg).await;
        assert_eq!(menu[usize::from(current)].name, crate::platform::EXTRA_NAME);
    }

    /// B takes A's extra screen and the OS numbers it anew as it reshapes
    /// it (Windows' driver restarts): B shows it as its extra screen, and
    /// it stays.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_renumbered_extra_screen_stays_the_takers_extra_screen() {
        let (host, identity, addr, os) = fake_display_host(2, &[]);
        let a = paired_as(&host, &identity, addr, "Pad A").await;
        let b = paired_as(&host, &identity, addr, "Pad B").await;
        let (_conn_a, mut ctl_a) = connect_with_video(&identity, addr, &a, "Pad A").await;
        let (menu, _) = wait_for(&mut ctl_a, displays_msg).await;
        ctl_a
            .send(&ControlMessage::SelectDisplay {
                index: extra_offer(&menu),
            })
            .await
            .unwrap();
        let (menu, current) = wait_for(&mut ctl_a, displays_msg).await;
        assert_eq!(menu[usize::from(current)].name, crate::platform::EXTRA_NAME);

        let (_conn_b, mut ctl_b) = connect_with_video(&identity, addr, &b, "Pad B").await;
        let (menu, _) = wait_for(&mut ctl_b, displays_msg).await;
        os.renumber.store(true, std::sync::atomic::Ordering::SeqCst);
        ctl_b
            .send(&ControlMessage::SelectDisplay {
                index: extra_offer(&menu),
            })
            .await
            .unwrap();
        let (menu, current) = wait_for(&mut ctl_b, displays_msg).await;
        assert_eq!(
            menu[usize::from(current)].name,
            crate::platform::EXTRA_NAME,
            "{menu:?}"
        );
        let (menu, current) = wait_for(&mut ctl_a, displays_msg).await;
        assert_eq!(current, 0, "{menu:?}");
        let displays = host.displays();
        assert!(displays.extend_wanted(b.fingerprint()));
        assert!(
            displays.extra_screen(b.fingerprint()).is_some(),
            "not removed"
        );
    }

    /// B asks for A's extra screen as the other kind, and the OS fails to
    /// make it after A's screen was removed: A is told and moves to the
    /// main display, and both stay in session.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_take_of_the_extra_screen_moves_the_other_tablet() {
        let (host, identity, addr, os) = fake_display_host(2, &[]);
        let a = paired_as(&host, &identity, addr, "Pad A").await;
        let b = paired_as(&host, &identity, addr, "Pad B").await;
        let (_conn_a, mut ctl_a) = connect_with_video(&identity, addr, &a, "Pad A").await;
        let (menu, _) = wait_for(&mut ctl_a, displays_msg).await;
        let fill = extra_offer(&menu);
        assert!(menu[usize::from(fill)].name.contains("fill"), "{menu:?}");
        ctl_a
            .send(&ControlMessage::SelectDisplay { index: fill })
            .await
            .unwrap();
        let (menu, current) = wait_for(&mut ctl_a, displays_msg).await;
        assert_eq!(menu[usize::from(current)].name, crate::platform::EXTRA_NAME);

        let (_conn_b, mut ctl_b) = connect_with_video(&identity, addr, &b, "Pad B").await;
        let (menu, _) = wait_for(&mut ctl_b, displays_msg).await;
        let sharp = menu
            .iter()
            .position(|d| d.name.contains("sharpest"))
            .unwrap();
        os.refuse.store(true, std::sync::atomic::Ordering::SeqCst);
        ctl_b
            .send(&ControlMessage::SelectDisplay {
                index: u8::try_from(sharp).unwrap(),
            })
            .await
            .unwrap();
        let (menu, current) = wait_for(&mut ctl_b, displays_msg).await;
        assert_eq!(current, 0, "B stays on the main display: {menu:?}");

        let (menu, current) = wait_for(&mut ctl_a, displays_msg).await;
        assert_eq!(current, 0, "{menu:?}");
        assert!(menu.iter().all(|d| d.name != crate::platform::EXTRA_NAME));
        let region = wait_for(&mut ctl_a, set_region_msg).await;
        assert!(region.width <= 3000 && region.height <= 2000, "{region:?}");
        assert_eq!(names(&host), ["Pad A", "Pad B"]);
    }

    /// With an OS that makes two extra screens, two tablets are extra
    /// screens at once: neither is moved for the other, each lists only
    /// its own, and the one that leaves removes only its own.
    #[tokio::test(flavor = "multi_thread")]
    async fn two_tablets_are_extra_screens_at_once() {
        let (host, identity, addr, os) = fake_display_host(2, &[]);
        os.screens.store(2, std::sync::atomic::Ordering::SeqCst);
        let a = paired_as(&host, &identity, addr, "Pad A").await;
        let b = paired_as(&host, &identity, addr, "Pad B").await;
        let (_conn_a, mut ctl_a) = connect_with_video(&identity, addr, &a, "Pad A").await;
        let (menu, _) = wait_for(&mut ctl_a, displays_msg).await;
        ctl_a
            .send(&ControlMessage::SelectDisplay {
                index: extra_offer(&menu),
            })
            .await
            .unwrap();
        let (menu, current) = wait_for(&mut ctl_a, displays_msg).await;
        assert_eq!(menu[usize::from(current)].name, crate::platform::EXTRA_NAME);

        let (_conn_b, mut ctl_b) = connect_with_video(&identity, addr, &b, "Pad B").await;
        let (menu, _) = wait_for(&mut ctl_b, displays_msg).await;
        assert!(menu.iter().all(|d| d.name != crate::platform::EXTRA_NAME));
        ctl_b
            .send(&ControlMessage::SelectDisplay {
                index: extra_offer(&menu),
            })
            .await
            .unwrap();
        let (menu, current) = wait_for(&mut ctl_b, displays_msg).await;
        assert_eq!(menu[usize::from(current)].name, crate::platform::EXTRA_NAME);
        let extras = menu
            .iter()
            .filter(|d| d.name == crate::platform::EXTRA_NAME)
            .count();
        assert_eq!(extras, 1, "B lists its own only: {menu:?}");

        // A keeps its own: it is not moved.
        let moved = tokio::time::timeout(
            std::time::Duration::from_millis(300),
            wait_for(&mut ctl_a, displays_msg),
        )
        .await;
        assert!(moved.is_err(), "{moved:?}");
        let displays = host.displays();
        let (fa, fb) = (a.fingerprint(), b.fingerprint());
        let shown = (displays.chosen(fa), displays.chosen(fb));
        assert!(shown.0.is_some_and(|id| displays.is_extra(id)));
        assert!(shown.1.is_some_and(|id| displays.is_extra(id)));
        assert_ne!(shown.0, shown.1);

        ctl_b.send(&ControlMessage::Goodbye).await.unwrap();
        until(|| displays.extra_screen(fb).is_none()).await;
        assert!(displays.extra_screen(fa).is_some());
        assert!(displays.still_shows(fa, shown.0));
        assert_eq!(names(&host), ["Pad A"]);
    }

    /// The pen's route to each extra screen is that screen's own: its
    /// place, and its own input (Linux).
    #[test]
    fn each_extra_screen_has_its_own_pen_route() {
        use std::sync::atomic::Ordering;
        let (displays, os) = crate::displays::tests::fake(&[]);
        os.screens.store(2, Ordering::SeqCst);
        os.own_input.store(true, Ordering::SeqCst);
        displays.set_session_limit(2);
        let wanted = crate::platform::ExtraScreen {
            viewport: (1920, 1200),
            area: (1920, 1200),
            picture: (1920, 1200),
            sharp: false,
            step: 0,
        };
        let extra_for = |owner| {
            let index = displays.extend(owner, wanted, &|| {}).unwrap();
            displays.switch(owner, index).unwrap().id
        };
        let a = extra_for(ib_transport::Fingerprint([1; 32]));
        let b = extra_for(ib_transport::Fingerprint([2; 32]));

        let at = ib_geometry::DesktopPoint { x: 1.0, y: 1.0 };
        let sample = ib_protocol::PenSample::default();
        for (id, place) in [(b, 1), (a, 0)] {
            let route = display_route(displays, id);
            assert_eq!(route.extra_screen, Some(place));
            route.own_input.unwrap().emit(&sample, at).unwrap();
        }
        assert_eq!(*os.inputs.lock().unwrap(), [b, a]);
        let main = display_route(displays, displays.all()[0].id);
        assert!(main.extra_screen.is_none() && main.own_input.is_none());
    }

    #[expect(clippy::needless_pass_by_value, reason = "the shape `wait_for` takes")]
    fn touch_msg(m: ControlMessage) -> Option<bool> {
        match m {
            ControlMessage::TouchGestures { native } => Some(native),
            _ => None,
        }
    }

    /// A session that gets its picture later (here a tablet whose main
    /// display can't be captured, which then chooses another display) sets
    /// up touch for the picture: real touch where the fingers are.
    #[tokio::test(flavor = "multi_thread")]
    async fn touch_follows_the_picture() {
        let (host, identity, addr, os) = fake_display_host(2, &[(2, (1920, 1080))]);
        os.main_broken
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let a = paired_as(&host, &identity, addr, "Pad A").await;
        let (_conn_a, mut ctl_a) = connect_with_video(&identity, addr, &a, "Pad A").await;
        assert!(!wait_for(&mut ctl_a, touch_msg).await, "no picture");

        ctl_a
            .send(&ControlMessage::SelectDisplay { index: 1 })
            .await
            .unwrap();
        assert!(wait_for(&mut ctl_a, touch_msg).await, "a picture now");
    }

    fn encoder_msg(m: ControlMessage) -> Option<(String, bool, bool)> {
        match m {
            ControlMessage::Encoder {
                name,
                software,
                first_choice,
            } => Some((name, software, first_choice)),
            _ => None,
        }
    }

    /// A tablet with a picture is told which encoder it comes from once
    /// the encoder runs. The fake screen gives frames in memory, which
    /// only the software encoder takes: with nothing chosen and no
    /// fallback, it is the host's intended encoder.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_tablet_is_told_the_encoder() {
        let (host, identity, addr, _sink) = several_host(1);
        let a = paired_as(&host, &identity, addr, "Pad A").await;
        let (_conn, mut ctl) = connect_with_video(&identity, addr, &a, "Pad A").await;
        let (name, software, first_choice) = wait_for(&mut ctl, encoder_msg).await;
        assert!(software, "{name}");
        assert!(first_choice);
        assert_ne!(name, "");
    }

    /// A new picture on another display runs a new encoder, the same kind
    /// as before: the tablet isn't told of it again.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_picture_on_the_same_encoder_says_nothing() {
        let (host, identity, addr, _os) = fake_display_host(1, &[(2, (1920, 1080))]);
        let a = paired_as(&host, &identity, addr, "Pad A").await;
        let (_conn, mut ctl) = connect_with_video(&identity, addr, &a, "Pad A").await;
        wait_for(&mut ctl, encoder_msg).await;
        ctl.send(&ControlMessage::SelectDisplay { index: 1 })
            .await
            .unwrap();
        let (mut moved, mut told) = (false, 0);
        let quiet = std::time::Duration::from_millis(700);
        while let Ok(msg) = tokio::time::timeout(quiet, ctl.recv()).await {
            let msg = msg.unwrap();
            moved |= matches!(msg, ControlMessage::SetRegion(_));
            told += usize::from(encoder_msg(msg).is_some());
        }
        assert!(moved, "the picture moved to the other display");
        assert_eq!(told, 0, "the same encoder again");
    }

    /// An app before 0.9 can't read `Encoder`, so it is never sent one.
    /// The session is short: a software encoder held long would make
    /// another test's software encoder run shared, at a lower rate.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_older_app_is_not_told_the_encoder() {
        let (host, identity, addr, _sink) = several_host(1);
        let a = paired_as(&host, &identity, addr, "Pad A").await;
        let (conn, mut ctl) =
            connect_with_video_at(&identity, addr, &a, "Pad A", ib_protocol::ENCODER_MINOR - 1)
                .await;
        let mut video = within(conn.accept_video()).await.unwrap();
        within(video.recv()).await.expect("the encoder runs");
        let quiet = std::time::Duration::from_millis(300);
        while let Ok(msg) = tokio::time::timeout(quiet, ctl.recv()).await {
            assert!(
                encoder_msg(msg.unwrap()).is_none(),
                "Encoder sent to an app that can't read it"
            );
        }
    }

    /// A tablet without a picture tries again when another tablet's
    /// session ends: its capture may work now.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_tablet_without_a_picture_tries_again() {
        let (host, identity, addr, os) = fake_display_host(2, &[]);
        os.main_broken
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let a = paired_as(&host, &identity, addr, "Pad A").await;
        let b = paired_as(&host, &identity, addr, "Pad B").await;
        let (_conn_a, mut ctl_a) = connect_with_video(&identity, addr, &a, "Pad A").await;
        assert!(!wait_for(&mut ctl_a, touch_msg).await, "no picture");

        os.main_broken
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let (_conn_b, mut ctl_b) = connect_with_video(&identity, addr, &b, "Pad B").await;
        assert!(wait_for(&mut ctl_b, touch_msg).await, "B has a picture");
        ctl_b.send(&ControlMessage::Goodbye).await.unwrap();
        assert!(wait_for(&mut ctl_a, touch_msg).await, "A has one now");
        assert_eq!(names(&host), ["Pad A"]);
    }

    /// A tablet whose capture stopped (it didn't start, even after the
    /// retries) gets its picture back by choosing the display it shows
    /// again.
    #[tokio::test(flavor = "multi_thread")]
    async fn choosing_the_shown_display_again_restarts_a_stopped_capture() {
        let (host, identity, addr, os) = fake_display_host(2, &[(2, (1920, 1080))]);
        os.start_broken
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let a = paired_as(&host, &identity, addr, "Pad A").await;
        let (conn, mut ctl) = connect_with_video(&identity, addr, &a, "Pad A").await;
        let (_, current) = wait_for(&mut ctl, displays_msg).await;
        until(|| host.problems().has(crate::ProblemKind::ScreenCapture)).await;

        os.start_broken
            .store(false, std::sync::atomic::Ordering::SeqCst);
        ctl.send(&ControlMessage::SelectDisplay { index: current })
            .await
            .unwrap();
        // The tablet sees the video stream with its first frame.
        let mut video = within(conn.accept_video()).await.unwrap();
        within(video.recv()).await.expect("the picture is back");
        until(|| !host.problems().has(crate::ProblemKind::ScreenCapture)).await;
    }

    /// Choosing the display already shown while its picture runs (a
    /// mis-tap) keeps that picture: the tablet gets the menu again and
    /// capture is not opened again.
    #[tokio::test(flavor = "multi_thread")]
    async fn choosing_the_shown_display_again_keeps_a_running_picture() {
        use std::sync::atomic::Ordering::SeqCst;
        let (host, identity, addr, os) = fake_display_host(2, &[(2, (1920, 1080))]);
        let a = paired_as(&host, &identity, addr, "Pad A").await;
        let (conn, mut ctl) = connect_with_video(&identity, addr, &a, "Pad A").await;
        let (_, current) = wait_for(&mut ctl, displays_msg).await;
        let mut video = within(conn.accept_video()).await.unwrap();
        within(video.recv()).await.expect("a picture");
        let opened = os.opened.load(SeqCst);

        ctl.send(&ControlMessage::SelectDisplay { index: current })
            .await
            .unwrap();
        let (_, again) = wait_for(&mut ctl, displays_msg).await;
        assert_eq!(again, current);
        // A restart would open capture again right after the menu.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(os.opened.load(SeqCst), opened);
        assert!(!host.problems().has(crate::ProblemKind::ScreenCapture));
    }

    /// A tablet whose capture stopped (it didn't start, even after the
    /// retries) tries again when the displays change (here when another
    /// tablet comes and goes): its capture may work now.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_tablet_whose_capture_stopped_tries_again() {
        let (host, identity, addr, os) = fake_display_host(2, &[]);
        os.start_broken
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let a = paired_as(&host, &identity, addr, "Pad A").await;
        let b = paired_as(&host, &identity, addr, "Pad B").await;
        let (conn_a, _ctl_a) = connect_with_video(&identity, addr, &a, "Pad A").await;
        until(|| host.problems().has(crate::ProblemKind::ScreenCapture)).await;

        os.start_broken
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let (_conn_b, mut ctl_b) = connect_with_video(&identity, addr, &b, "Pad B").await;
        assert!(wait_for(&mut ctl_b, touch_msg).await, "B has a picture");
        ctl_b.send(&ControlMessage::Goodbye).await.unwrap();
        let mut video = within(conn_a.accept_video()).await.unwrap();
        within(video.recv()).await.expect("A has its picture now");
        assert_eq!(names(&host), ["Pad A"]);
    }

    /// A fake screen that changes every 20 ms, as a desktop in use, and
    /// counts the ones open in `live`.
    struct Ticking {
        screen: ib_capture::FakeScreenSource,
        live: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Drop for Ticking {
        fn drop(&mut self) {
            self.live.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    impl ib_capture::ScreenSource for Ticking {
        fn name(&self) -> &'static str {
            "ticking fake"
        }

        fn displays(&self) -> Result<Vec<ib_capture::Display>, ib_capture::CaptureError> {
            self.screen.displays()
        }

        fn start(&mut self, region: Region) -> Result<(), ib_capture::CaptureError> {
            self.screen.start(region)
        }

        fn next_frame(
            &mut self,
            timeout: std::time::Duration,
        ) -> Result<Option<ib_capture::Frame>, ib_capture::CaptureError> {
            std::thread::sleep(timeout.min(std::time::Duration::from_millis(20)));
            self.screen.next_frame(timeout)
        }
    }

    /// Two tablets on the main display read one shared capture, as the
    /// Wayland portal's one stream is read: both get pictures, one capture
    /// is open at a time, and it closes once both have left.
    #[tokio::test(flavor = "multi_thread")]
    async fn two_tablets_share_one_capture_of_the_main_display() {
        let live = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let most = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (opened, highest) = (Arc::clone(&live), Arc::clone(&most));
        let shared = ib_capture::SharedSource::new("shared fake", move || {
            let now = opened.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            highest.fetch_max(now, std::sync::atomic::Ordering::SeqCst);
            Ok(Box::new(Ticking {
                screen: ib_capture::FakeScreenSource::default().frames_within(320, 200),
                live: Arc::clone(&opened),
            }) as Box<dyn ib_capture::ScreenSource>)
        });
        let main = shared.clone();
        let (host, identity, addr, _sink) = several_host_capturing(
            2,
            Arc::new(move |display| {
                Ok(match display {
                    None => Box::new(main.consumer()) as Box<dyn ib_capture::ScreenSource>,
                    Some(_) => fake_screen(),
                })
            }),
        );
        let a = paired_as(&host, &identity, addr, "Pad A").await;
        let b = paired_as(&host, &identity, addr, "Pad B").await;
        let (conn_a, mut ctl_a) = connect_with_video(&identity, addr, &a, "Pad A").await;
        let (conn_b, mut ctl_b) = connect_with_video(&identity, addr, &b, "Pad B").await;
        let mut videos = Vec::new();
        for conn in [&conn_a, &conn_b] {
            let mut video = within(conn.accept_video()).await.unwrap();
            let first = within(video.recv()).await.unwrap();
            assert_eq!(first.kind, ib_protocol::FrameKind::Key);
            videos.push(video);
        }
        // Both go on getting frames from the one capture.
        for video in &mut videos {
            for _ in 0..3 {
                within(video.recv()).await.unwrap();
            }
        }
        assert_eq!(shared.consumers(), 2);
        assert_eq!(most.load(std::sync::atomic::Ordering::SeqCst), 1);

        ctl_a.send(&ControlMessage::Goodbye).await.unwrap();
        ctl_b.send(&ControlMessage::Goodbye).await.unwrap();
        // The source is dropped after the hub's lock is let go, so it may
        // still live a moment after the hub shows it closed.
        until(|| !shared.is_open() && live.load(std::sync::atomic::Ordering::SeqCst) == 0).await;
    }

    /// With several tablets, one that takes the extra screen from the
    /// other moves the other to the main display: its session goes on
    /// there, with a new display list and a picture of the main display.
    ///
    /// Adds a real extra display to this Mac for a few seconds (windows
    /// may shift). Needs the Screen Recording permission, and no host
    /// running that already made a tablet an extra screen. Run with:
    /// `cargo test -p ib-host --lib a_taken_extra_screen_moves_the_other_tablet -- --ignored --nocapture`
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "creates a real virtual display; needs the Screen Recording permission"]
    async fn a_taken_extra_screen_moves_the_other_tablet() {
        assert!(crate::platform::extend_supported(), "macOS only");
        let real = crate::platform::displays();
        let identity = Identity::generate().unwrap();
        let config = HostConfig {
            host_name: "Host".into(),
            bind: "127.0.0.1:0".parse().unwrap(),
            region: real[0].bounds,
            pen_features: PenFeatures::default(),
            keyboard: false,
            touch: false,
            video: true,
            max_sessions: 2,
        };
        let (pen, _pen_rx) = std::sync::mpsc::channel();
        let host = Host::new(identity.clone(), config, PairingStore::in_memory(), pen).unwrap();
        let addr = host.local_addr().unwrap();
        tokio::spawn(host.clone().run(|_| {}));
        let a = paired_as(&host, &identity, addr, "Pad A").await;
        let b = paired_as(&host, &identity, addr, "Pad B").await;
        let (conn_a, mut ctl_a) = connect_with_video(&identity, addr, &a, "Pad A").await;
        let (_conn_b, mut ctl_b) = connect_with_video(&identity, addr, &b, "Pad B").await;
        let displays = |m| match m {
            ControlMessage::Displays { displays, current } => Some((displays, current)),
            _ => None,
        };
        let (menu, _) = wait_for(&mut ctl_a, displays).await;
        let offer = |menu: &[ib_protocol::DisplayInfo]| {
            u8::try_from(menu.iter().position(|d| d.bounds.width == 0).unwrap()).unwrap()
        };
        ctl_a
            .send(&ControlMessage::SelectDisplay {
                index: offer(&menu),
            })
            .await
            .unwrap();
        let (menu, current) = wait_for(&mut ctl_a, displays).await;
        assert_eq!(menu[usize::from(current)].name, crate::platform::EXTRA_NAME);

        let (menu, _) = wait_for(&mut ctl_b, displays).await;
        ctl_b
            .send(&ControlMessage::SelectDisplay {
                index: offer(&menu),
            })
            .await
            .unwrap();
        let (menu, current) = wait_for(&mut ctl_b, displays).await;
        assert_eq!(menu[usize::from(current)].name, crate::platform::EXTRA_NAME);
        // A is told it shows the main display now, and stays in session.
        let (menu, current) = wait_for(&mut ctl_a, displays).await;
        assert_eq!(current, 0, "{menu:?}");
        assert!(menu.iter().all(|d| d.name != crate::platform::EXTRA_NAME));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(500), conn_a.closed())
                .await
                .is_err()
        );
        let mut video = conn_a.accept_video().await.unwrap();
        let key = loop {
            let chunk = within(video.recv()).await.unwrap();
            if chunk.kind == ib_protocol::FrameKind::Key && chunk.width > 0 {
                break chunk;
            }
        };
        println!("A after the take: picture {}x{}", key.width, key.height);
    }

    /// Apps from before the display menu stop reading the control stream at
    /// a message they don't know, so they must not get the display list.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_older_app_is_not_sent_the_display_list() {
        let (identity, addr, offer) = host().await;
        let endpoint = ib_transport::ClientEndpoint::new(Identity::generate().unwrap()).unwrap();
        let conn = within(endpoint.connect(addr, identity.fingerprint()))
            .await
            .unwrap();
        let mut ctl = conn.open_control().await.unwrap();
        let hello = ib_protocol::ClientHello {
            version: ib_protocol::ProtocolVersion {
                major: ib_protocol::PROTOCOL_VERSION.major,
                minor: ib_protocol::DISPLAY_CHOICE_MINOR - 1,
            },
            device_name: "Old tablet".into(),
            caps: Capabilities {
                video_codecs: vec![],
                max_width: 1920,
                max_height: 1080,
                max_fps: 60,
                pen: PenFeatures::default(),
            },
            screen_width: 1920,
            screen_height: 1200,
        };
        within(ib_session::client_handshake(
            &mut ctl,
            hello,
            Some((offer.secret.0, "Old tablet".into())),
            false,
        ))
        .await
        .unwrap();
        let quiet = std::time::Duration::from_millis(300);
        while let Ok(msg) = tokio::time::timeout(quiet, ctl.recv()).await {
            assert!(
                !matches!(msg.unwrap(), ControlMessage::Displays { .. }),
                "display list sent to an app that can't read it"
            );
        }
    }

    /// Reads control messages until one matches.
    async fn wait_for<T>(
        ctl: &mut ib_transport::Control,
        mut pick: impl FnMut(ControlMessage) -> Option<T>,
    ) -> T {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if let Some(found) = pick(ctl.recv().await.unwrap()) {
                    return found;
                }
            }
        })
        .await
        .expect("the host did not answer")
    }

    /// The tablet becomes an extra screen from its display menu: a new
    /// display appears with the tablet's shape, the picture and the pen
    /// move to it, it follows a rotation, and it goes away again when the
    /// tablet chooses a real display.
    ///
    /// Adds a real extra display to this Mac for a few seconds (windows
    /// may shift). Needs the Screen Recording permission, and no host
    /// running that already made the tablet an extra screen. Run with:
    /// `cargo test -p ib-host --lib the_tablet_becomes_an_extra_screen -- --ignored --nocapture`
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "creates a real virtual display; needs the Screen Recording permission"]
    #[expect(
        clippy::too_many_lines,
        reason = "one session walked through every step"
    )]
    async fn the_tablet_becomes_an_extra_screen() {
        assert!(crate::platform::extend_supported(), "macOS only");
        let real = crate::platform::displays();
        let identity = Identity::generate().unwrap();
        let config = HostConfig {
            host_name: "Host".into(),
            bind: "127.0.0.1:0".parse().unwrap(),
            region: real[0].bounds,
            pen_features: PenFeatures::default(),
            keyboard: false,
            touch: false,
            video: true,
            max_sessions: 1,
        };
        let (pen, pen_rx) = std::sync::mpsc::channel();
        let host = Host::new(identity.clone(), config, PairingStore::in_memory(), pen).unwrap();
        let addr = host.local_addr().unwrap();
        let offer = host.open_pairing().await.unwrap();
        tokio::spawn(host.run(|_| {}));

        let endpoint = ib_transport::ClientEndpoint::new(Identity::generate().unwrap()).unwrap();
        let conn = endpoint
            .connect(addr, identity.fingerprint())
            .await
            .unwrap();
        let mut ctl = conn.open_control().await.unwrap();
        let hello = ib_protocol::ClientHello {
            version: ib_protocol::PROTOCOL_VERSION,
            device_name: "Tablet".into(),
            caps: Capabilities {
                video_codecs: vec![VideoCodec::H264],
                max_width: 1920,
                max_height: 1088,
                max_fps: 60,
                pen: PenFeatures::default(),
            },
            screen_width: 1920,
            screen_height: 1200,
        };
        ib_session::client_handshake(
            &mut ctl,
            hello,
            Some((offer.secret.0, "Tablet".into())),
            false,
        )
        .await
        .unwrap();
        let displays = |m| match m {
            ControlMessage::Displays { displays, current } => Some((displays, current)),
            _ => None,
        };
        // This tablet's decoder takes less than its screen, so there are
        // two offers: fill the tablet, or a sharp picture.
        let (listed, _) = wait_for(&mut ctl, displays).await;
        assert_eq!(listed.len(), real.len() + 2, "the offers come last");
        let mut video = conn.accept_video().await.unwrap();
        let main = video.recv().await.unwrap();

        // Become an extra screen that fills the tablet.
        let fill = u8::try_from(real.len()).unwrap();
        ctl.send(&ControlMessage::SelectDisplay { index: fill })
            .await
            .unwrap();
        let (listed, current) = wait_for(&mut ctl, displays).await;
        let extra = &listed[usize::from(current)];
        println!("extra screen: {extra:?}");
        assert_eq!(extra.name, crate::platform::EXTRA_NAME);
        assert_eq!((extra.bounds.width, extra.bounds.height), (2560, 1600));
        // The extra display itself, then larger text, more space, and the
        // other kind.
        assert_eq!(listed.len(), real.len() + 4, "{listed:?}");
        assert!(
            pen_rx.try_iter().any(
                |i| matches!(i, PenInput::Session(_, Input::SetDisplay(id, ..)) if !real.iter().any(|d| d.id == id))
            )
        );
        let frame = loop {
            let f = video.recv().await.unwrap();
            // The extra screen has another shape than the main display.
            if (f.width, f.height) != (main.width, main.height) {
                break f;
            }
        };
        println!("fill: picture {}x{}", frame.width, frame.height);
        assert_eq!((frame.width, frame.height), (1740, 1088));

        // The sharp kind: exactly what the decoder takes, nothing scaled.
        let sharp = u8::try_from(listed.len() - 1).unwrap();
        ctl.send(&ControlMessage::SelectDisplay { index: sharp })
            .await
            .unwrap();
        let (listed, current) = wait_for(&mut ctl, displays).await;
        let extra = &listed[usize::from(current)];
        assert_eq!(extra.name, crate::platform::EXTRA_NAME);
        assert_eq!((extra.bounds.width, extra.bounds.height), (1920, 1088));
        let frame = loop {
            let f = video.recv().await.unwrap();
            if f.width == 1920 {
                break f;
            }
        };
        println!("sharp: picture {}x{}", frame.width, frame.height);
        assert_eq!((frame.width, frame.height), (1920, 1088));

        // More space: a step with more points, scaled into the same picture.
        let more = listed
            .iter()
            .position(|d| d.name.starts_with("Extra screen: more space"))
            .expect("a more-space step is offered");
        assert!(
            listed
                .iter()
                .all(|d| !d.name.starts_with("Extra screen: larger text")),
            "pixel for pixel is already the largest text"
        );
        ctl.send(&ControlMessage::SelectDisplay {
            index: u8::try_from(more).unwrap(),
        })
        .await
        .unwrap();
        let (listed, current) = wait_for(&mut ctl, displays).await;
        let extra = &listed[usize::from(current)];
        assert_eq!((extra.bounds.width, extra.bounds.height), (2192, 1240));
        let frame = loop {
            let f = video.recv().await.unwrap();
            if f.height < 1088 {
                break f;
            }
        };
        println!("more space: picture {}x{}", frame.width, frame.height);
        assert_eq!(frame.width, 1920);

        // The tablet is rotated: the display takes its new shape.
        ctl.send(&ControlMessage::Viewport {
            width: 1200,
            height: 1920,
        })
        .await
        .unwrap();
        let (listed, current) = wait_for(&mut ctl, displays).await;
        let extra = &listed[usize::from(current)];
        // The size step is kept.
        assert_eq!((extra.bounds.width, extra.bounds.height), (1240, 2192));
        let frame = loop {
            let f = video.recv().await.unwrap();
            if f.height > f.width {
                break f;
            }
        };
        println!("portrait: picture {}x{}", frame.width, frame.height);

        // Back to a real display: the extra one goes away.
        ctl.send(&ControlMessage::SelectDisplay { index: 0 })
            .await
            .unwrap();
        let (listed, current) = wait_for(&mut ctl, displays).await;
        assert_eq!(current, 0);
        assert_eq!(listed.len(), real.len() + 2);
        assert!(listed.iter().all(|d| d.name != crate::platform::EXTRA_NAME));
        assert_eq!(crate::platform::displays().len(), real.len());
    }

    /// The tablet's display menu, against the real screens: the picture and
    /// the mapped region move to the second display and back.
    ///
    /// Needs two displays and the Screen Recording permission (macOS only
    /// so far). Run with:
    /// `cargo test -p ib-host --lib the_tablet_switches_displays -- --ignored --nocapture`
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs two real displays and the Screen Recording permission"]
    async fn the_tablet_switches_displays() {
        let all = crate::platform::displays();
        assert!(all.len() >= 2, "connect a second display");
        let identity = Identity::generate().unwrap();
        let config = HostConfig {
            host_name: "Host".into(),
            bind: "127.0.0.1:0".parse().unwrap(),
            region: all[0].bounds,
            pen_features: PenFeatures::default(),
            keyboard: false,
            touch: false,
            video: true,
            max_sessions: 1,
        };
        let (pen, pen_rx) = std::sync::mpsc::channel();
        let host = Host::new(identity.clone(), config, PairingStore::in_memory(), pen).unwrap();
        let addr = host.local_addr().unwrap();
        let offer = host.open_pairing().await.unwrap();
        tokio::spawn(host.run(|_| {}));

        let endpoint = ib_transport::ClientEndpoint::new(Identity::generate().unwrap()).unwrap();
        let conn = endpoint
            .connect(addr, identity.fingerprint())
            .await
            .unwrap();
        let mut ctl = conn.open_control().await.unwrap();
        let hello = ib_protocol::ClientHello {
            version: ib_protocol::PROTOCOL_VERSION,
            device_name: "Tablet".into(),
            caps: Capabilities {
                video_codecs: vec![VideoCodec::H264],
                max_width: 1920,
                max_height: 1088,
                max_fps: 60,
                pen: PenFeatures::default(),
            },
            screen_width: 1920,
            screen_height: 1200,
        };
        ib_session::client_handshake(
            &mut ctl,
            hello,
            Some((offer.secret.0, "Tablet".into())),
            false,
        )
        .await
        .unwrap();
        let listed = wait_for(&mut ctl, |m| match m {
            ControlMessage::Displays { displays, current } => Some((displays, current)),
            _ => None,
        })
        .await;
        // On macOS the list ends with the offers to be an extra screen.
        let offers = all.len() + 2 * usize::from(crate::platform::extend_supported());
        assert_eq!((listed.0.len(), listed.1), (offers, 0));

        let mut video = conn.accept_video().await.unwrap();
        let first = video.recv().await.unwrap();
        println!("display 1: picture {}x{}", first.width, first.height);

        for (index, display) in [(1u8, &all[1]), (0u8, &all[0])] {
            ctl.send(&ControlMessage::SelectDisplay { index })
                .await
                .unwrap();
            let current = wait_for(&mut ctl, |m| match m {
                ControlMessage::Displays { current, .. } => Some(current),
                _ => None,
            })
            .await;
            assert_eq!(current, index);
            let region = wait_for(&mut ctl, |m| match m {
                ControlMessage::SetRegion(r) => Some(r),
                _ => None,
            })
            .await;
            assert!(
                region.width <= display.bounds.width && region.height <= display.bounds.height,
                "{region:?} is not on {:?}",
                display.bounds
            );
            // The pen follows, and the picture restarts with a keyframe.
            assert!(pen_rx.try_iter().any(
                |i| matches!(i, PenInput::Session(_, Input::SetDisplay(id, ..)) if id == display.id)
            ));
            let key = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    let chunk = video.recv().await.unwrap();
                    if chunk.kind == ib_protocol::FrameKind::Key {
                        return chunk;
                    }
                }
            })
            .await
            .expect("no picture from the new display");
            println!(
                "{}: region {}x{}, picture {}x{}",
                display.name, region.width, region.height, key.width, key.height
            );
        }
    }

    /// The secret in the QR code works once, whoever uses it: a tablet that
    /// is already paired doesn't leave it open for the next scanner.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_pairing_secret_is_spent_by_a_known_tablet_too() {
        let (identity, addr, offer) = host().await;
        let tablet = Identity::generate().unwrap();
        let endpoint = ib_transport::ClientEndpoint::new(tablet).unwrap();
        for expect_ok in [true, false] {
            let conn = endpoint
                .connect(addr, identity.fingerprint())
                .await
                .unwrap();
            let joined = join(&conn, Some(offer.secret)).await;
            assert_eq!(joined.is_ok(), expect_ok, "{joined:?}");
            conn.close("done");
        }
        // Still paired: it gets in without the secret.
        let conn = endpoint
            .connect(addr, identity.fingerprint())
            .await
            .unwrap();
        join(&conn, None).await.unwrap();
    }

    /// A host that stops ends the tablet's session: the tablet sees its
    /// connection close instead of waiting for the idle timeout.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stopping_host_ends_the_session() {
        let (host, identity, addr, offer) = running_host().await;
        let endpoint = ib_transport::ClientEndpoint::new(Identity::generate().unwrap()).unwrap();
        let conn = endpoint
            .connect(addr, identity.fingerprint())
            .await
            .unwrap();
        join(&conn, Some(offer.secret)).await.unwrap();
        let mut status = host.status();
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            status.wait_for(|s| s.tablet().is_some()),
        )
        .await
        .expect("the session started")
        .unwrap();
        host.end_session();
        assert_eq!(host.status().borrow().tablets, []);
        tokio::time::timeout(std::time::Duration::from_secs(3), conn.closed())
            .await
            .expect("the tablet's connection closed");
    }

    /// Where UDP is blocked, or over `adb reverse`, the whole session runs
    /// on the TCP fallback: pairing, then a reconnect without the secret.
    /// A tablet on the loopback came through adb, so it is told "USB".
    #[tokio::test(flavor = "multi_thread")]
    async fn a_tablet_pairs_and_reconnects_over_tcp() {
        let (identity, addr, offer) = host().await;
        let endpoint = ib_transport::ClientEndpoint::new(Identity::generate().unwrap()).unwrap();
        for secret in [Some(offer.secret), None] {
            let conn = endpoint
                .connect_tcp(addr, identity.fingerprint())
                .await
                .unwrap();
            let hello = join(&conn, secret).await.unwrap();
            assert_eq!(hello.transport, ib_protocol::TransportKind::Usb);
            conn.close("done");
        }
    }

    /// A host that can type tells the tablet so, and what the tablet types
    /// reaches the pen thread (which injects it in order with the pen).
    #[tokio::test(flavor = "multi_thread")]
    async fn typing_on_the_tablet_reaches_the_computer() {
        let identity = Identity::generate().unwrap();
        let config = HostConfig {
            host_name: "Host".into(),
            bind: "127.0.0.1:0".parse().unwrap(),
            region: Region {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            pen_features: PenFeatures::default(),
            keyboard: true,
            touch: true,
            video: false,
            max_sessions: 1,
        };
        let (pen, pen_rx) = std::sync::mpsc::channel();
        let host = Host::new(identity.clone(), config, PairingStore::in_memory(), pen).unwrap();
        let addr = host.local_addr().unwrap();
        let offer = host.open_pairing().await.unwrap();
        tokio::spawn(Arc::clone(&host).run(|_| {}));
        let endpoint = ib_transport::ClientEndpoint::new(Identity::generate().unwrap()).unwrap();
        let conn = endpoint
            .connect(addr, identity.fingerprint())
            .await
            .unwrap();
        let mut ctl = conn.open_control().await.unwrap();
        let hello = ib_protocol::ClientHello {
            version: ib_protocol::PROTOCOL_VERSION,
            device_name: "Tablet".into(),
            caps: Capabilities {
                video_codecs: vec![],
                max_width: 1920,
                max_height: 1080,
                max_fps: 60,
                pen: PenFeatures::default(),
            },
            screen_width: 1920,
            screen_height: 1200,
        };
        ib_session::client_handshake(
            &mut ctl,
            hello,
            Some((offer.secret.0, "Tablet".into())),
            false,
        )
        .await
        .unwrap();
        let available = wait_for(&mut ctl, |m| match m {
            ControlMessage::Keyboard { available } => Some(available),
            _ => None,
        })
        .await;
        assert!(available);
        assert!(
            host.status().borrow().tablets[0].keyboard,
            "the window says the keyboard works"
        );
        let meta = wait_for(&mut ctl, |m| match m {
            ControlMessage::KeyNames { meta, .. } => Some(meta),
            _ => None,
        })
        .await;
        assert_eq!(meta, crate::platform::key_names()[0]);
        // Real touch needs the picture under the fingers: a pen-only session
        // scrolls and pinches even on a host that injects touch.
        let native = wait_for(&mut ctl, |m| match m {
            ControlMessage::TouchGestures { native } => Some(native),
            _ => None,
        })
        .await;
        assert!(!native);
        ctl.send(&ControlMessage::Text("paint\n".into()))
            .await
            .unwrap();
        ctl.send(&ControlMessage::Key {
            key: ib_protocol::Key::Meta,
            modifiers: ib_protocol::Modifiers::NONE,
        })
        .await
        .unwrap();
        let (mut text, mut key) = (None, None);
        while text.is_none() || key.is_none() {
            match pen_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap()
            {
                PenInput::Session(_, Input::Text(t)) => text = Some(t),
                PenInput::Session(_, Input::Key(k, _)) => key = Some(k),
                _ => {}
            }
        }
        assert_eq!(text.as_deref(), Some("paint\n"));
        assert_eq!(key, Some(ib_protocol::Key::Meta));
    }

    /// ADR-0017: a tablet that can't reach the computer shows a code; typed
    /// here while pairing is open, the host dials the tablet, which pairs
    /// over that connection and says where it listens. Without pairing open
    /// and paired tablets, or with a mistyped code, nothing is dialled.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_typed_tablet_code_pairs_a_tablet_the_host_dials() {
        let identity = Identity::generate().unwrap();
        let config = HostConfig {
            host_name: "Host".into(),
            bind: "127.0.0.1:0".parse().unwrap(),
            region: Region {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            pen_features: PenFeatures::default(),
            keyboard: false,
            touch: false,
            video: false,
            max_sessions: 1,
        };
        let (pen, pen_rx) = std::sync::mpsc::channel();
        std::mem::forget(pen_rx);
        let host = Host::new(identity.clone(), config, PairingStore::in_memory(), pen).unwrap();
        tokio::spawn(Arc::clone(&host).run(|_| {}));

        let tablet = Identity::generate().unwrap();
        let listener = ib_transport::TabletListener::bind(
            &tablet,
            "127.0.0.1:0".parse().unwrap(),
            [identity.fingerprint()],
        )
        .unwrap();
        let at = listener.local_addr().unwrap();
        let std::net::SocketAddr::V4(at4) = at else {
            unreachable!()
        };
        let refused = host
            .dial_tablet_code(&ib_protocol::tablet_code::encode(at4))
            .await
            .unwrap_err();
        assert!(
            format!("{refused:#}").contains("not a tablet's address"),
            "no code names this machine: {refused:#}"
        );
        let closed = host.dial_tablet_at(at).await.unwrap_err();
        assert!(
            format!("{closed:#}").contains("pairing isn't open"),
            "{closed:#}"
        );
        assert!(
            host.dial_tablet_code("K7Q4-MZP3").await.is_err(),
            "mistyped"
        );

        let offer = host.open_pairing().await.unwrap();
        let (dialled, accepted) = tokio::join!(host.dial_tablet_at(at), listener.accept());
        dialled.unwrap();
        let conn = accepted.unwrap().unwrap();
        let mut ctl = conn.open_control().await.unwrap();
        let hello = ib_protocol::ClientHello {
            version: ib_protocol::PROTOCOL_VERSION,
            device_name: "Tablet".into(),
            caps: Capabilities {
                video_codecs: vec![],
                max_width: 1920,
                max_height: 1088,
                max_fps: 0,
                pen: PenFeatures::default(),
            },
            screen_width: 1920,
            screen_height: 1200,
        };
        ib_session::client_handshake(
            &mut ctl,
            hello,
            Some((offer.secret.0, "Tablet".into())),
            false,
        )
        .await
        .unwrap();
        assert_eq!(host.paired_count().await, 1);

        let wifi: SocketAddr = "10.200.71.98:27841".parse().unwrap();
        ctl.send(&ControlMessage::Addresses(vec![wifi]))
            .await
            .unwrap();
        let fingerprint = tablet.fingerprint();
        let mut remembered = Vec::new();
        for _ in 0..100 {
            remembered = host.store.lock().await.addresses(fingerprint);
            if !remembered.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(remembered, [wifi]);

        // Once per session: a second report changes nothing. The Pong
        // comes after the host handled it.
        let other: SocketAddr = "10.200.71.99:27841".parse().unwrap();
        ctl.send(&ControlMessage::Addresses(vec![other]))
            .await
            .unwrap();
        ctl.send(&ControlMessage::Ping { t0_us: 1 }).await.unwrap();
        while !matches!(ctl.recv().await.unwrap(), ControlMessage::Pong { .. }) {}
        assert_eq!(host.store.lock().await.addresses(fingerprint), [wifi]);
    }

    /// A code that has been on the screen too long no longer pairs.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_expired_pairing_code_is_refused() {
        let identity = Identity::generate().unwrap();
        let config = HostConfig {
            host_name: "Host".into(),
            bind: "127.0.0.1:0".parse().unwrap(),
            region: Region {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            pen_features: PenFeatures::default(),
            keyboard: false,
            touch: false,
            video: false,
            max_sessions: 1,
        };
        let (pen, pen_rx) = std::sync::mpsc::channel();
        std::mem::forget(pen_rx);
        let host = Host::new(identity.clone(), config, PairingStore::in_memory(), pen).unwrap();
        let addr = host.local_addr().unwrap();
        let offer = host.open_pairing().await.unwrap();
        // Shown long ago.
        host.pairing.lock().await.as_mut().unwrap().1 -=
            PAIRING_VALID + std::time::Duration::from_secs(1);
        tokio::spawn(host.run(|_| {}));
        let endpoint = ib_transport::ClientEndpoint::new(Identity::generate().unwrap()).unwrap();
        let conn = endpoint
            .connect(addr, identity.fingerprint())
            .await
            .unwrap();
        assert!(join(&conn, Some(offer.secret)).await.is_err());
    }

    #[test]
    fn tether_addresses_sort_first() {
        assert!(is_probably_tether("192.168.42.129".parse().unwrap()));
        assert!(!is_probably_tether("10.200.111.151".parse().unwrap()));
    }

    /// Tethering first, the local network next, VPNs and tunnels last; no
    /// loopback, link-local or repeated addresses.
    #[test]
    fn addresses_are_ordered_tether_lan_then_tunnels() {
        let interfaces = [
            ("utun4", "10.101.22.78"),
            ("en0", "192.168.1.20"),
            ("Tailscale", "100.101.102.103"),
            ("lo0", "127.0.0.1"),
            ("en7", "192.168.42.129"),
            ("wg0", "10.8.0.2"),
            ("en5", "169.254.10.1"),
            ("Ethernet", "100.64.0.1"),
            ("en1", "10.0.0.7"),
            ("ppp0", "172.16.5.5"),
            ("en0", "192.168.1.20"),
            ("tap0", "10.9.0.3"),
            ("ipsec0", "10.10.0.4"),
            ("zt3jnm", "10.147.17.2"),
        ]
        .map(|(name, ip)| (name.to_owned(), ip.parse().unwrap()));
        let order: Vec<String> = order_addrs(interfaces)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            order,
            [
                "192.168.42.129",
                "192.168.1.20",
                "10.0.0.7",
                "10.101.22.78",
                "100.101.102.103",
                "10.8.0.2",
                "100.64.0.1",
                "172.16.5.5",
                "10.9.0.3",
                "10.10.0.4",
                "10.147.17.2",
            ]
        );
        assert!(!is_probably_tunnel("en0", "100.128.0.1".parse().unwrap()));
        let lan: Ipv4Addr = "10.20.30.40".parse().unwrap();
        for windows_vpn in [
            "OpenVPN TAP-Windows6",
            "OpenVPN Wintun",
            "OpenVPN Data Channel Offload",
            "PANGP Virtual Ethernet Adapter",
            "Cisco AnyConnect Secure Mobility Client Connection",
            "ProtonVPN TUN",
            "Local Area Connection* 12 (WireGuard Tunnel)",
        ] {
            assert!(is_probably_tunnel(windows_vpn, lan), "{windows_vpn}");
        }
        for windows_lan in ["Ethernet", "Ethernet 3", "Wi-Fi", "vEthernet (WSL)"] {
            assert!(!is_probably_tunnel(windows_lan, lan), "{windows_lan}");
        }
        assert!(!is_probably_tunnel(
            "en0",
            "100.63.255.255".parse().unwrap()
        ));
    }
}

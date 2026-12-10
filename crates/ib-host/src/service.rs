//! The host as a service: everything `inkbridge-host` starts, as a library
//! call, so the command line and the tray app run the same thing.
//!
//! [`Service::start`] sets up the OS integrations, the pen thread and the
//! network host and runs it in the background; [`Service::status`] follows
//! what it does; [`Service::shutdown`] stops it and releases the pen.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ib_inject::{FakePenSink, KeySink, PenSink, PointerSink};
use ib_session::PairingStore;
use ib_transport::PairingOffer;

use crate::leftovers::{self, LeftoverScreens};
use crate::pen_thread::{self, PenInput, SinkFactory};
use crate::problems::{Problems, Runner};
use crate::{Host, HostConfig, HostStatus, platform, storage};

/// What each tablet showed last, in the config folder (see
/// [`crate::displays`]).
const DISPLAYS_FILE: &str = "displays.txt";

/// How to start the host. The defaults are the plain `inkbridge-host`.
#[derive(Debug, Clone)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent switches, as the settings and flags set them"
)]
pub struct ServiceOptions {
    pub port: u16,
    /// Display to show, numbered from 1 as `--list-displays` prints them.
    pub display: Option<usize>,
    /// Advanced: keep `adb reverse` set up for tablets on a USB cable.
    pub adb: bool,
    /// Log pen events instead of injecting them (testing).
    pub fake_sink: bool,
    /// Where the identity, pairings and settings live; `None` is the
    /// user's ([`storage::config_dir`]). Tests pass a folder of their own.
    pub config_dir: Option<PathBuf>,
    /// Who runs the host, for the fixes of [`HostStatus::problems`].
    pub runner: Runner,
    /// "Several tablets at once" (ADR-0014): up to [`max_tablets`] tablets
    /// in session, each with its own picture, one pen drawing at a time.
    /// Off: one tablet, which another takes the computer over from.
    ///
    /// [`max_tablets`]: Self::max_tablets
    pub several_tablets: bool,
    /// How many tablets at once while `several_tablets` is on.
    pub max_tablets: usize,
    /// Advanced: the encode device to use ([`crate::video::encoders`]);
    /// `None` chooses automatically (hardware, the capture GPU's first).
    pub encoder: Option<String>,
    /// Advanced (macOS): capture any display with the Screen Recording
    /// permission instead of the ones chosen in the system picker
    /// (ADR-0020). Only the app shows the picker: the terminal and
    /// background host always capture directly.
    pub direct_capture: bool,
    /// Extra screens a crashed host left on the desktop. Tests pass
    /// [`LeftoverScreens::Leave`]: they must never change the displays.
    pub leftover_screens: LeftoverScreens,
}

/// Tablets at once while "Several tablets at once" is on, unless set.
pub const DEFAULT_MAX_TABLETS: usize = 2;

impl ServiceOptions {
    /// Tablets in session at once: one while "Several tablets at once" is
    /// off.
    pub fn max_sessions(&self) -> usize {
        if self.several_tablets {
            self.max_tablets.max(1)
        } else {
            1
        }
    }

    /// Whether the screen is captured only once chosen in macOS's picker
    /// (ADR-0020): in the app, unless direct capture is turned on.
    pub fn screen_picked(&self) -> bool {
        self.runner == Runner::App && !self.direct_capture
    }
}

impl Default for ServiceOptions {
    fn default() -> Self {
        Self {
            port: ib_protocol::DEFAULT_PORT,
            display: None,
            adb: false,
            fake_sink: false,
            config_dir: None,
            runner: Runner::default(),
            several_tablets: false,
            max_tablets: DEFAULT_MAX_TABLETS,
            encoder: None,
            direct_capture: false,
            leftover_screens: LeftoverScreens::default(),
        }
    }
}

/// A running host's network side, its name and folder: cheap to clone,
/// and stays usable (as a stopped host) after the service stops.
#[derive(Clone)]
pub struct ServiceHandle {
    host: Arc<Host>,
    name: String,
    config_dir: PathBuf,
}

impl std::fmt::Debug for ServiceHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServiceHandle")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl ServiceHandle {
    pub fn host(&self) -> &Arc<Host> {
        &self.host
    }

    /// This computer's name as tablets show it.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Where the host keeps its identity and pairings.
    pub fn config_dir(&self) -> &std::path::Path {
        &self.config_dir
    }
}

/// A running host.
pub struct Service {
    host: Arc<Host>,
    pen_tx: std::sync::mpsc::Sender<PenInput>,
    pen_thread: Option<std::thread::JoinHandle<()>>,
    task: tokio::task::JoinHandle<()>,
    /// Clears a missing permission's problem once the OS grants it.
    recheck: tokio::task::JoinHandle<()>,
    config_dir: PathBuf,
    name: String,
}

impl std::fmt::Debug for Service {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Service")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl Service {
    /// Starts the host. Call from inside a Tokio runtime.
    pub fn start(options: &ServiceOptions) -> anyhow::Result<Self> {
        platform::init_process();
        crate::video::choose_encoder(options.encoder.clone());
        #[cfg(target_os = "macos")]
        ib_capture::set_mac_capture(if options.screen_picked() {
            ib_capture::MacCapture::Picker
        } else {
            ib_capture::MacCapture::Direct
        });
        // After a crash or restart the driver's monitor may be left on the
        // desktop; it belongs there only while a tablet is an extra screen.
        leftovers::at_startup(options.leftover_screens, platform::extend_by_default());

        let dir = options
            .config_dir
            .clone()
            .unwrap_or_else(storage::config_dir);
        let identity = storage::load_or_create_identity(&dir)?;
        let store = PairingStore::load(&dir.join("paired-devices.txt"))?;
        // Each tablet starts on the display it showed last.
        if let Err(e) = platform::remember_displays_in(&dir.join(DISPLAYS_FILE)) {
            tracing::warn!("the displays tablets showed last are not known: {e}");
        }
        let problems = Problems::new(options.runner);
        #[cfg(all(target_os = "linux", feature = "wayland"))]
        if crate::wayland::is_wayland_session() && !options.fake_sink {
            // Pointer control is only needed when the pressure pen (uinput)
            // isn't set up; asking for less keeps the desktop's dialog simple.
            let probe = ib_geometry::Region {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            };
            let uinput = ib_inject::UinputPenSink::new(probe).is_ok();
            if let Err(e) = crate::wayland::connect(&dir, !uinput) {
                tracing::warn!("Wayland screen sharing unavailable: {e:#}");
                problems.raise(crate::HostProblem::wayland_portal(
                    options.runner,
                    &format!("{e:#}"),
                ));
            }
        }
        // Where the pen starts, until a tablet's session puts it elsewhere.
        let start = match options.display {
            Some(number) => Some(platform::select_display(number)?),
            None => platform::main_display(),
        };
        let region = match &start {
            Some(display) if options.display.is_some() => display.bounds,
            _ => platform::primary_display(),
        };
        let on = start.as_ref().filter(|d| !d.primary).map(|d| d.id);
        // The app shows the permissions it lacks in its window instead.
        if options.runner == Runner::Cli {
            platform::explain_permissions();
        }

        let fake = options.fake_sink;
        let make_sink: SinkFactory = if fake {
            Box::new(|| Ok(Box::new(LoggingSink(FakePenSink::default())) as Box<dyn PenSink>))
        } else {
            Box::new(move || platform::pen_sink(region, on))
        };
        let (pen_features, keyboard, touch) = probe_pen(fake, region, on, &problems);
        let sink_on = start.map(|d| (d.id, d.bounds));
        let (pen_tx, pen_thread) = pen_thread::spawn(make_sink, region, sink_on, problems.clone())?;

        let name = platform::host_name();
        let config = HostConfig {
            host_name: name.clone(),
            bind: SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), options.port),
            region,
            pen_features,
            keyboard,
            touch,
            video: platform::video_supported(),
            max_sessions: options.max_sessions(),
        };
        let host = Host::with_problems(identity, config, store, pen_tx.clone(), problems.clone())?;
        tracing::info!(
            addr = %host.local_addr()?,
            ?region,
            config = %dir.display(),
            tablets_at_once = options.max_sessions(),
            "host listening"
        );
        // Cable links: tethering and iPads (usbmuxd) need no setup.
        for link in crate::links::defaults() {
            host.add_link(link);
        }
        if options.adb
            && let Some(link) = adb_link(crate::adb::find_adb(), host.local_addr()?.port())
        {
            host.add_link(link);
        }
        let task = tokio::spawn(host.clone().run(|name| {
            tracing::info!(device = name, "paired; pairing is closed");
        }));
        let recheck = tokio::spawn(recheck_permissions(problems));
        Ok(Self {
            host,
            pen_tx,
            pen_thread: Some(pen_thread),
            task,
            recheck,
            config_dir: dir,
            name,
        })
    }

    /// The network host (pairing, paired tablets, the session).
    pub fn host(&self) -> &Arc<Host> {
        &self.host
    }

    /// Follows the host's status.
    pub fn status(&self) -> tokio::sync::watch::Receiver<HostStatus> {
        self.host.status()
    }

    /// This computer's name as tablets show it.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Where the host keeps its identity and pairings.
    pub fn config_dir(&self) -> &std::path::Path {
        &self.config_dir
    }

    /// Opens pairing; the offer is what the QR code shows.
    pub async fn open_pairing(&self) -> anyhow::Result<PairingOffer> {
        self.host.open_pairing().await
    }

    /// What answers about this host without holding on to it (the
    /// control endpoint, [`crate::control::answer`]).
    pub fn handle(&self) -> ServiceHandle {
        ServiceHandle {
            host: self.host.clone(),
            name: self.name.clone(),
            config_dir: self.config_dir.clone(),
        }
    }

    /// Stops the host: ends the tablet's session, removes the extra screen
    /// (it would stay on the desktop after the process), stops writing down
    /// the tablets' displays and releases the pen.
    ///
    /// Returns once the host's port is free (at most [`PORT_WAIT`]), so a
    /// host started next (a restart for new settings) gets the same port,
    /// the one tablets know.
    pub fn shutdown(mut self) {
        let port = self.host.local_addr().ok().map(|a| a.port());
        self.host.end_session();
        self.host.close_endpoint();
        self.task.abort();
        self.recheck.abort();
        platform::stop_displays();
        let _ = self.pen_tx.send(PenInput::Shutdown);
        if let Some(t) = self.pen_thread.take() {
            let _ = t.join();
        }
        drop(self);
        if let Some(port) = port
            && !wait_until_free(port, PORT_WAIT)
        {
            tracing::warn!(port, "the host's port is still in use after stopping");
        }
    }
}

/// How long stopping waits for the port to be released.
pub const PORT_WAIT: Duration = Duration::from_secs(3);

/// Whether `port` can be bound again within `limit`, trying every 20 ms:
/// QUIC's UDP socket and the TCP fallback's listener, on IPv6 and IPv4 (a
/// dual-stack socket holds both). They go when the last task holding the
/// host ends, on the runtime's other threads.
fn wait_until_free(port: u16, limit: Duration) -> bool {
    let free = || {
        [
            SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), port),
            SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), port),
        ]
        .iter()
        .all(|&a| std::net::UdpSocket::bind(a).is_ok() && std::net::TcpListener::bind(a).is_ok())
    };
    let start = std::time::Instant::now();
    loop {
        if free() {
            return true;
        }
        if start.elapsed() >= limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// What the pen backend delivers (probed once, to advertise it): its
/// features, whether it types and whether it injects real touch. A backend
/// that can't be used is raised in `problems`.
fn probe_pen(
    fake: bool,
    region: ib_geometry::Region,
    display: Option<u64>,
    problems: &Problems,
) -> (ib_protocol::PenFeatures, bool, bool) {
    let probe = |s: &mut dyn PenSink| {
        (
            s.features(),
            s.keys().is_some(),
            s.pointer().is_some_and(PointerSink::native_touch),
        )
    };
    if fake {
        return probe(&mut FakePenSink::default());
    }
    platform::pen_sink(region, display).map_or_else(
        |e| {
            tracing::warn!("{e}");
            problems.pen_failed(&e);
            (ib_protocol::PenFeatures::default(), false, false)
        },
        |mut s| probe(&mut *s),
    )
}

/// Clears a missing permission's problem once the user has granted it.
async fn recheck_permissions(problems: Problems) {
    loop {
        tokio::time::sleep(PERMISSION_RECHECK).await;
        problems.recheck(crate::problems::granted);
    }
}

/// How often a missing permission is looked at again: the user grants it
/// in the OS's settings while Inkbridge runs.
const PERMISSION_RECHECK: std::time::Duration = std::time::Duration::from_secs(2);

/// The Advanced adb link, if adb was found. Without adb the host runs
/// without it: everything else still works, so it is no reason to stop.
fn adb_link(adb: Option<PathBuf>, port: u16) -> Option<Arc<crate::links::AdbLink>> {
    let Some(adb) = adb else {
        tracing::warn!(
            "{} Tablets can't connect through adb.",
            crate::adb::NOT_FOUND
        );
        return None;
    };
    tracing::info!(adb = %adb.display(), "tablets on a USB cable with USB debugging connect through adb");
    Some(Arc::new(crate::links::AdbLink::new(adb, port)))
}

/// Fake sink that logs each injected event (`--fake-sink`).
struct LoggingSink(FakePenSink);

impl PenSink for LoggingSink {
    fn name(&self) -> &'static str {
        "logging-fake"
    }

    fn features(&self) -> ib_protocol::PenFeatures {
        self.0.features()
    }

    fn emit(
        &mut self,
        s: &ib_protocol::PenSample,
        at: ib_geometry::DesktopPoint,
    ) -> Result<(), ib_inject::InjectError> {
        tracing::info!(x = at.x, y = at.y, pressure = s.pressure, state = ?s.state, "pen");
        self.0.emit(s, at)
    }

    fn release(&mut self) -> Result<(), ib_inject::InjectError> {
        tracing::info!("pen released");
        self.0.release()
    }

    fn keys(&mut self) -> Option<&mut dyn KeySink> {
        Some(self)
    }
}

impl KeySink for LoggingSink {
    fn type_text(&mut self, text: &str) -> Result<(), ib_inject::InjectError> {
        tracing::info!(text, "typed");
        self.0.type_text(text)
    }

    fn key(
        &mut self,
        key: ib_protocol::Key,
        modifiers: ib_protocol::Modifiers,
    ) -> Result<(), ib_inject::InjectError> {
        tracing::info!(?key, ?modifiers, "key");
        self.0.key(key, modifiers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only the app shows macOS's screen picker, unless direct capture is
    /// turned on; the terminal and background host capture directly.
    #[test]
    fn only_the_app_waits_for_the_screen_to_be_picked() {
        let app = ServiceOptions {
            runner: Runner::App,
            ..ServiceOptions::default()
        };
        assert!(app.screen_picked());
        let direct = ServiceOptions {
            direct_capture: true,
            ..app
        };
        assert!(!direct.screen_picked());
        for runner in [Runner::Cli, Runner::Background] {
            let host = ServiceOptions {
                runner,
                ..ServiceOptions::default()
            };
            assert!(!host.screen_picked(), "{runner:?}");
        }
    }

    /// The whole host starts on a free port with a fake pen, reports no
    /// tablet, opens pairing on request and stops cleanly, keeping to its
    /// own folder (never the user's pairings and identity).
    #[tokio::test(flavor = "multi_thread")]
    async fn the_service_starts_reports_and_stops() {
        let dir =
            std::env::temp_dir().join(format!("inkbridge-service-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let service = Service::start(&ServiceOptions {
            port: 0,
            fake_sink: true,
            config_dir: Some(dir.clone()),
            leftover_screens: LeftoverScreens::Leave,
            ..ServiceOptions::default()
        })
        .unwrap();
        assert_eq!(service.config_dir(), dir);
        let mut status = service.status();
        assert_eq!(status.borrow().tablets, []);
        assert_eq!(status.borrow().problems, [], "the fake pen works");
        let offer = service.open_pairing().await.unwrap();
        assert!(offer.to_uri().starts_with("inkbridge:pair?"));
        status.changed().await.unwrap();
        assert!(status.borrow().pairing_open);
        service.host().close_pairing().await;
        assert!(!service.status().borrow().pairing_open);
        service.shutdown();
        assert!(
            dir.join("host-cert.der").exists(),
            "identity kept in the test's folder"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression: restarting for new settings bound a different port,
    /// because the old host still held its socket; tablets know the old
    /// one. Stopping now returns once the port is free.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_restarted_host_gets_the_same_port() {
        let dir = std::env::temp_dir().join(format!("inkbridge-port-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let options = |port| ServiceOptions {
            port,
            fake_sink: true,
            config_dir: Some(dir.clone()),
            leftover_screens: LeftoverScreens::Leave,
            ..ServiceOptions::default()
        };
        let first = Service::start(&options(0)).unwrap();
        let port = first.host().local_addr().unwrap().port();
        first.shutdown();
        let second = Service::start(&options(port)).unwrap();
        assert_eq!(second.host().local_addr().unwrap().port(), port);
        second.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// "Several tablets at once" is off by default: one tablet, which
    /// another takes the computer over from (ADR-0013). On, the limit is
    /// two unless set.
    #[test]
    fn several_tablets_are_off_by_default_and_two_when_on() {
        let off = ServiceOptions::default();
        assert!(!off.several_tablets);
        assert_eq!(off.max_sessions(), 1);
        let on = ServiceOptions {
            several_tablets: true,
            ..ServiceOptions::default()
        };
        assert_eq!(on.max_sessions(), 2);
        let three = ServiceOptions {
            max_tablets: 3,
            ..on.clone()
        };
        assert_eq!(three.max_sessions(), 3);
        let off_with_a_limit = ServiceOptions {
            several_tablets: false,
            ..three
        };
        assert_eq!(off_with_a_limit.max_sessions(), 1);
    }

    /// adb wanted but missing: the host starts without the adb link.
    #[test]
    fn a_missing_adb_is_left_out_not_an_error() {
        assert!(adb_link(None, 1).is_none());
        assert!(adb_link(Some(PathBuf::from("adb")), 1).is_some());
    }
}

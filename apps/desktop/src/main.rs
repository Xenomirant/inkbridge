//! Inkbridge for the computer: the host in the tray (Windows, Linux) or the
//! menu bar (macOS).
//!
//! It runs the same [`ib_host::service::Service`] as `inkbridge-host` in the
//! background. The tray icon shows whether a tablet is connected; its menu
//! and a small window show the details of each connected tablet, pair
//! tablets and manage pairings.
//! Closing the window keeps Inkbridge running; "Quit" stops it.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
// Tauri hands commands their arguments (the app handle) by value.
#![allow(clippy::needless_pass_by_value)]

use ib_host::control::{self, Endpoint, Reply, Request};
use ib_host::leftovers::LeftoverScreens;
use ib_host::settings;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ib_host::service::{Service, ServiceOptions};
use ib_host::{HostProblem, HostStatus, ProblemKind, Runner, TabletStatus};
use serde::Serialize;
use tauri::image::Image;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, RunEvent, WindowEvent};

const TRAY_ID: &str = "inkbridge";

/// The running host, until "Quit", and what follows its status.
struct AppState {
    service: Mutex<Option<Service>>,
    tray: Mutex<Option<(TrayIcon, MenuItem<tauri::Wry>)>>,
}

impl AppState {
    fn with<T>(&self, f: impl FnOnce(&Service) -> T) -> Result<T, String> {
        let guard = self
            .service
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .as_ref()
            .map(f)
            .ok_or_else(|| "Inkbridge is stopping".to_owned())
    }
}

/// A connected tablet, for the window.
#[derive(Debug, Clone, Serialize, PartialEq)]
struct TabletView {
    name: String,
    link: &'static str,
    protocol: &'static str,
    rtt_ms: Option<f64>,
    /// The display it shows; `None` for the main display.
    display: Option<String>,
    keyboard: bool,
}

/// A paired tablet, for the window.
#[derive(Debug, Clone, Serialize, PartialEq)]
struct PairedView {
    name: String,
    fingerprint: String,
    last_used: String,
}

/// Something that keeps Inkbridge from working fully, for the window.
#[derive(Debug, Clone, Serialize, PartialEq)]
struct ProblemView {
    /// [`ProblemKind::id`], for "Open System Settings".
    kind: &'static str,
    summary: String,
    fix: String,
    /// macOS: a System Settings pane fixes it ([`open_settings`]).
    settings: bool,
    /// The fix takes effect once Inkbridge starts again ([`restart_app`]).
    restart: bool,
}

fn problem_view(p: &HostProblem) -> ProblemView {
    ProblemView {
        kind: p.kind.id(),
        summary: p.summary.clone(),
        fix: p.fix.clone(),
        settings: cfg!(target_os = "macos") && p.kind.settings_url().is_some(),
        restart: p.kind.needs_restart(),
    }
}

/// Everything the window shows.
#[derive(Debug, Clone, Serialize, PartialEq)]
struct StatusView {
    computer: String,
    /// The tablets in session, in the order they connected.
    tablets: Vec<TabletView>,
    pairing_open: bool,
    paired: Vec<PairedView>,
    problems: Vec<ProblemView>,
}

/// A pairing code to show.
#[derive(Debug, Clone, Serialize)]
struct PairingView {
    svg: String,
    uri: String,
    minutes: u64,
    /// What to say when the firewall keeps tablets from connecting here.
    firewall: Option<&'static str>,
}

fn tablet_view(t: &TabletStatus, rtt: Option<Duration>) -> TabletView {
    TabletView {
        name: t.name.clone(),
        link: if t.usb { "USB" } else { "Wi-Fi" },
        protocol: if t.tcp { "TCP" } else { "QUIC" },
        rtt_ms: rtt.map(|d| d.as_secs_f64() * 1000.0),
        display: t.display.clone(),
        keyboard: t.keyboard,
    }
}

fn days_ago(last_used: u64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    match now.saturating_sub(last_used) / 86_400 {
        0 => "today".into(),
        1 => "yesterday".into(),
        n => format!("{n} days ago"),
    }
}

async fn status_view(state: &AppState) -> Result<StatusView, String> {
    let (host, computer) = state.with(|s| (s.host().clone(), s.name().to_owned()))?;
    let status = host.status().borrow().clone();
    let mut devices = host.paired_devices().await;
    devices.sort_by_key(|d| std::cmp::Reverse(d.last_used));
    let paired = devices
        .into_iter()
        .map(|d| PairedView {
            name: d.name,
            fingerprint: d.fingerprint.to_hex(),
            last_used: days_ago(d.last_used),
        })
        .collect();
    Ok(StatusView {
        computer,
        tablets: status
            .tablets
            .iter()
            .map(|t| tablet_view(t, host.tablet_rtt(t.fingerprint)))
            .collect(),
        pairing_open: status.pairing_open,
        paired,
        problems: status.problems.iter().map(problem_view).collect(),
    })
}

#[tauri::command]
async fn status(state: tauri::State<'_, AppState>) -> Result<StatusView, String> {
    status_view(&state).await
}

#[tauri::command]
async fn open_pairing(state: tauri::State<'_, AppState>) -> Result<PairingView, String> {
    let host = state.with(|s| s.host().clone())?;
    let offer = host.open_pairing().await.map_err(|e| format!("{e:#}"))?;
    let uri = offer.to_uri();
    let code = qrcode::QrCode::new(uri.as_bytes()).map_err(|e| e.to_string())?;
    let svg = code
        .render::<qrcode::render::svg::Color>()
        .min_dimensions(260, 260)
        .quiet_zone(true)
        .build();
    let blocked = ib_host::firewall::incoming_blocked_now().await;
    Ok(PairingView {
        svg,
        uri,
        minutes: ib_host::server::PAIRING_VALID.as_secs() / 60,
        firewall: (blocked == Some(true)).then_some(ib_host::firewall::BLOCKED_HINT),
    })
}

/// The code a tablet shows when it can't reach this computer: the host
/// dials the tablet (ADR-0017).
#[tauri::command]
async fn tablet_code(state: tauri::State<'_, AppState>, code: String) -> Result<(), String> {
    let host = state.with(|s| s.host().clone())?;
    host.dial_tablet_code(&code)
        .await
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
async fn close_pairing(state: tauri::State<'_, AppState>) -> Result<(), String> {
    let host = state.with(|s| s.host().clone())?;
    host.close_pairing().await;
    Ok(())
}

#[tauri::command]
async fn forget(state: tauri::State<'_, AppState>, fingerprint: String) -> Result<(), String> {
    let host = state.with(|s| s.host().clone())?;
    let fp = ib_transport::Fingerprint::from_hex(&fingerprint).ok_or("not a fingerprint")?;
    host.forget(fp).await.map_err(|e| format!("{e:#}"))
}

/// The Advanced section of the window.
#[derive(Debug, Clone, Serialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent switches, as the window shows them"
)]
struct AdvancedView {
    adb: bool,
    several_tablets: bool,
    autostart: bool,
    /// "windows" or "macos": which extra-screen setup applies.
    os: &'static str,
    /// Windows: whether the virtual display driver is installed.
    extra_screen_installed: bool,
    /// The video encoder chosen, `None` for automatic.
    encoder: Option<String>,
    /// The encoders to choose from, hardware first.
    encoders: Vec<EncoderView>,
    /// macOS: the screen is captured without the system picker (ADR-0020).
    direct_capture: bool,
    /// macOS: the picker can be used, so direct capture is a choice.
    screen_picker: bool,
}

/// A video encoder as the window lists it.
#[derive(Debug, Clone, Serialize)]
struct EncoderView {
    id: String,
    /// For people, the device and whether it is hardware.
    label: String,
}

fn encoder_views() -> Vec<EncoderView> {
    ib_host::video::encoders()
        .into_iter()
        .map(|e| EncoderView {
            label: format!(
                "{} ({})",
                e.device.name,
                if e.device.hardware {
                    "hardware"
                } else {
                    "software"
                }
            ),
            id: e.device.id,
        })
        .collect()
}

#[tauri::command]
fn advanced(app: AppHandle) -> AdvancedView {
    use tauri_plugin_autostart::ManagerExt;
    let settings = settings::load();
    AdvancedView {
        adb: settings.adb,
        several_tablets: settings.several_tablets,
        autostart: app.autolaunch().is_enabled().unwrap_or(false),
        os: std::env::consts::OS,
        extra_screen_installed: ib_host::platform::extend_supported(),
        encoder: settings.encoder,
        encoders: encoder_views(),
        direct_capture: settings.direct_capture,
        screen_picker: ib_host::platform::screen_picker_available(),
    }
}

#[tauri::command]
fn set_autostart(app: AppHandle, enabled: bool) -> Result<(), String> {
    use tauri_plugin_autostart::ManagerExt;
    let launcher = app.autolaunch();
    if enabled {
        launcher.enable()
    } else {
        launcher.disable()
    }
    .map_err(|e| e.to_string())
}

/// Turns USB through adb on or off; the host restarts to apply it. Turning
/// it on without adb changes nothing and tells the user why.
#[tauri::command]
async fn set_adb(app: AppHandle, enabled: bool) -> Result<(), String> {
    if enabled {
        let found = tauri::async_runtime::spawn_blocking(ib_host::adb::find_adb)
            .await
            .map_err(|e| e.to_string())?;
        adb_ready(found)?;
    }
    let mut s = settings::load();
    s.adb = enabled;
    settings::save(&s).map_err(|e| e.to_string())?;
    restart_service(&app)
}

/// Turns "Several tablets at once" on or off; the host restarts to apply
/// it (the tablets connected now connect again).
#[tauri::command]
async fn set_several_tablets(app: AppHandle, enabled: bool) -> Result<(), String> {
    let mut s = settings::load();
    s.several_tablets = enabled;
    settings::save(&s).map_err(|e| e.to_string())?;
    restart_service(&app)
}

/// Turns "Capture the screen without asking" on or off (macOS, ADR-0020);
/// the host restarts to apply it (the tablets connected now connect again).
#[tauri::command]
async fn set_direct_capture(app: AppHandle, enabled: bool) -> Result<(), String> {
    let mut s = settings::load();
    s.direct_capture = enabled;
    settings::save(&s).map_err(|e| e.to_string())?;
    restart_service(&app)
}

/// Chooses the video encoder (`None`: automatic); the host restarts to
/// apply it (the tablets connected now connect again).
#[tauri::command]
async fn set_encoder(app: AppHandle, id: Option<String>) -> Result<(), String> {
    let mut s = settings::load();
    s.encoder = id.filter(|id| id != "auto");
    settings::save(&s).map_err(|e| e.to_string())?;
    restart_service(&app)
}

/// Whether adb was found, as the window shows it.
fn adb_ready(found: Option<std::path::PathBuf>) -> Result<(), String> {
    found
        .map(|_| ())
        .ok_or_else(|| ib_host::adb::NOT_FOUND.to_owned())
}

/// Runs a one-time setup that asks for admin rights (Windows shows its
/// prompt) without blocking the window.
async fn admin_task(f: fn() -> anyhow::Result<()>) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(f)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
async fn install_extra_screen() -> Result<(), String> {
    #[cfg(windows)]
    {
        admin_task(|| {
            ib_host::vdd_setup::check_platform()?;
            ib_host::vdd_setup::install()
        })
        .await
    }
    #[cfg(not(windows))]
    {
        Err("only needed on Windows".into())
    }
}

#[tauri::command]
async fn remove_extra_screen() -> Result<(), String> {
    #[cfg(windows)]
    {
        admin_task(ib_host::vdd_setup::remove).await
    }
    #[cfg(not(windows))]
    {
        Err("only needed on Windows".into())
    }
}

/// Opens the pane of macOS System Settings that fixes a problem of kind
/// `kind` (an id from the status, never a URL from the window).
#[tauri::command]
fn open_settings(kind: String) -> Result<(), String> {
    let url = ProblemKind::from_id(&kind)
        .and_then(ProblemKind::settings_url)
        .ok_or("System Settings can't fix this")?;
    #[cfg(target_os = "macos")]
    {
        let status = ib_host::process::command("/usr/bin/open")
            .arg(url)
            .status()
            .map_err(|e| e.to_string())?;
        if status.success() {
            Ok(())
        } else {
            Err("System Settings didn't open".into())
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = url;
        Err("only on macOS".into())
    }
}

/// Starts Inkbridge again, as a new process: macOS applies a Screen
/// Recording grant only then. The exit stops the host first (see `main`),
/// so the new one gets its port.
#[tauri::command]
fn restart_app(app: AppHandle) {
    tracing::info!("restarting Inkbridge");
    app.request_restart();
}

#[tauri::command]
async fn fix_usb_routing() -> Result<(), String> {
    admin_task(|| ib_host::platform::set_usb_routing(true)).await
}

/// Whether this app serves the control endpoint, so its host is the only
/// one (ADR-0016) and may clean up after a crashed one.
static SERVING: AtomicBool = AtomicBool::new(false);

fn options() -> ServiceOptions {
    ServiceOptions {
        leftover_screens: LeftoverScreens::serving(SERVING.load(Ordering::Relaxed)),
        ..options_from(&settings::load())
    }
}

/// What the host starts with, given the app's settings.
fn options_from(settings: &settings::Settings) -> ServiceOptions {
    settings::options(settings, Runner::App)
}

/// Stops the host and starts it again with the current settings.
/// Starts the host with the current settings. The host spawns tasks and
/// binds its sockets on the async runtime, so this enters Tauri's runtime
/// first: commands without `async` run on the main thread, outside it.
fn start_service() -> anyhow::Result<Service> {
    in_runtime(|| Service::start(&options()))
}

/// Runs `f` inside Tauri's async runtime, from any thread.
fn in_runtime<T>(f: impl FnOnce() -> T) -> T {
    let handle = tauri::async_runtime::handle();
    let _entered = handle.inner().enter();
    f()
}

fn restart_service(app: &AppHandle) -> Result<(), String> {
    let state = app.state::<AppState>();
    let old = state
        .service
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(old) = old {
        old.shutdown();
    }
    let service = start_service().map_err(|e| format!("{e:#}"))?;
    *state
        .service
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(service);
    follow_status(app.clone());
    Ok(())
}

#[tauri::command]
fn quit(app: AppHandle) {
    stop(&app);
}

/// Stops the host and exits.
fn stop(app: &AppHandle) {
    stop_service(app);
    app.exit(0);
}

/// How long exiting waits for the host to stop.
const STOP_WAIT: Duration = Duration::from_secs(3);

/// Stops the host, if it runs: ends the session, removes the extra screen
/// and releases the pen. Waits at most [`STOP_WAIT`], so exiting can't hang.
fn stop_service(app: &AppHandle) {
    let service = app
        .state::<AppState>()
        .service
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(service) = service
        && !finishes_within(STOP_WAIT, move || service.shutdown())
    {
        tracing::warn!("Inkbridge didn't stop in time, exiting anyway");
    }
}

/// Runs `f` on its own thread; whether it finished within `limit`.
fn finishes_within(limit: Duration, f: impl FnOnce() + Send + 'static) -> bool {
    let (done_tx, done) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("inkbridge-stop".into())
        .spawn(move || {
            f();
            let _ = done_tx.send(());
        });
    spawned.is_ok() && done.recv_timeout(limit).is_ok()
}

fn show_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}

fn toggle_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        if w.is_visible().unwrap_or(false) {
            let _ = w.hide();
        } else {
            show_window(app);
        }
    }
}

/// One line for the tray's menu, naming every connected tablet.
fn summary(status: &HostStatus) -> String {
    let tablets: Vec<String> = status
        .tablets
        .iter()
        .map(|t| format!("{} ({})", t.name, if t.usb { "USB" } else { "Wi-Fi" }))
        .collect();
    let line = if !tablets.is_empty() {
        format!("Connected: {}", tablets.join(", "))
    } else if status.pairing_open {
        "Waiting for a tablet to pair".into()
    } else {
        "Waiting for your tablet".into()
    };
    match status.problems.len() {
        0 => line,
        1 => format!("{line} · 1 problem"),
        n => format!("{line} · {n} problems"),
    }
}

/// Windows shows at most this many characters of a tray tooltip.
const TOOLTIP_LIMIT: usize = 127;

/// The tray's tooltip: the summary, then each problem with its fix, cut
/// to `limit` characters.
fn tooltip(status: &HostStatus, limit: usize) -> String {
    let mut text = format!("Inkbridge: {}", summary(status));
    for p in &status.problems {
        text.push('\n');
        text.push_str(&p.summary);
        text.push(' ');
        text.push_str(&p.fix);
    }
    if text.chars().count() > limit {
        text = text.chars().take(limit.saturating_sub(1)).collect();
        text.push('…');
    }
    text
}

fn tray_icon(connected: bool) -> Option<Image<'static>> {
    let bytes: &[u8] = if cfg!(target_os = "macos") {
        include_bytes!("../icons/tray-template.png")
    } else if connected {
        include_bytes!("../icons/tray-connected.png")
    } else {
        include_bytes!("../icons/tray.png")
    };
    Image::from_bytes(bytes).ok()
}

fn build_tray(app: &AppHandle) -> tauri::Result<(TrayIcon, MenuItem<tauri::Wry>)> {
    let status_item = MenuItem::with_id(app, "status", "Starting…", false, None::<&str>)?;
    let open = MenuItem::with_id(app, "open", "Open Inkbridge", true, None::<&str>)?;
    let pair = MenuItem::with_id(app, "pair", "Pair a tablet…", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit Inkbridge", true, None::<&str>)?;
    let menu = Menu::with_items(
        app,
        &[
            &status_item,
            &PredefinedMenuItem::separator(app)?,
            &open,
            &pair,
            &PredefinedMenuItem::separator(app)?,
            &quit,
        ],
    )?;
    let mut builder = TrayIconBuilder::with_id(TRAY_ID)
        .tooltip("Inkbridge")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .icon_as_template(cfg!(target_os = "macos"))
        .on_menu_event(|app, event| match event.id().as_ref() {
            "open" => show_window(app),
            "pair" => {
                show_window(app);
                let _ = app.emit("pair", ());
            }
            "quit" => stop(app),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                toggle_window(tray.app_handle());
            }
        });
    if let Some(icon) = tray_icon(false) {
        builder = builder.icon(icon);
    }
    Ok((builder.build(app)?, status_item))
}

/// Keeps the tray and the window up to date: on every status change, and
/// every second while a tablet is connected (its round trip).
fn follow_status(app: AppHandle) {
    let Ok(mut status) = app.state::<AppState>().with(Service::status) else {
        return;
    };
    let Some((tray, status_item)) = app
        .state::<AppState>()
        .tray
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
    else {
        return;
    };
    tauri::async_runtime::spawn(async move {
        let mut last_connected = None;
        let mut before = status.borrow().clone();
        loop {
            let now = status.borrow_and_update().clone();
            notify_change(&app, &before, &now);
            before = now.clone();
            let limit = if cfg!(windows) {
                TOOLTIP_LIMIT
            } else {
                usize::MAX
            };
            let _ = tray.set_tooltip(Some(tooltip(&now, limit)));
            let _ = status_item.set_text(summary(&now));
            let connected = !now.tablets.is_empty();
            if last_connected != Some(connected) {
                let _ = tray.set_icon(tray_icon(connected));
                last_connected = Some(connected);
            }
            if let Ok(view) = status_view(&app.state::<AppState>()).await {
                let _ = app.emit("status", view);
            }
            let tick = tokio::time::sleep(Duration::from_secs(1));
            tokio::select! {
                changed = status.changed() => if changed.is_err() { return },
                () = tick, if connected => {}
            }
        }
    });
}

/// A short system notification when a tablet connects or pairs.
fn notify_change(app: &AppHandle, before: &HostStatus, now: &HostStatus) {
    use tauri_plugin_notification::NotificationExt;
    for body in news(before, now) {
        let _ = app
            .notification()
            .builder()
            .title("Inkbridge")
            .body(body)
            .show();
    }
}

/// What to notify between two statuses: each tablet that connected (one
/// that just paired says so instead).
fn news(before: &HostStatus, now: &HostStatus) -> Vec<String> {
    let paired = before.pairing_open && !now.pairing_open;
    now.tablets
        .iter()
        .filter(|t| {
            !before
                .tablets
                .iter()
                .any(|b| b.fingerprint == t.fingerprint)
        })
        .map(|t| {
            if paired {
                format!("{} is paired with this computer.", t.name)
            } else {
                format!(
                    "{} connected over {}.",
                    t.name,
                    if t.usb { "USB" } else { "Wi-Fi" }
                )
            }
        })
        .collect()
}

/// Serves the control endpoint (ADR-0016), so `inkbridge-host --status`,
/// `--pair`, `--set` and agents reach the app's host. A host already
/// running (in the background, or a terminal) is asked to stop first: the
/// app, started by the user, takes over.
async fn claim_endpoint() -> anyhow::Result<Option<control::Server>> {
    let at = Endpoint::for_user();
    match control::serve(&at).await {
        Ok(server) => return Ok(Some(server)),
        Err(control::ServeError::AlreadyRunning) => {}
        Err(e) => {
            tracing::warn!("{e}: the command line can't reach this host");
            return Ok(None);
        }
    }
    tracing::info!("another Inkbridge host is running; asking it to stop");
    if let Err(e) = control::send(&at, Request::Stop).await {
        tracing::warn!("asking it to stop: {e}");
    }
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(200)).await;
        match control::serve(&at).await {
            Ok(server) => return Ok(Some(server)),
            Err(control::ServeError::AlreadyRunning) => {}
            Err(e) => {
                tracing::warn!("{e}: the command line can't reach this host");
                return Ok(None);
            }
        }
    }
    anyhow::bail!("another Inkbridge host is running and didn't stop")
}

/// Answers the command line until the app quits.
async fn answer_requests(app: AppHandle, mut server: control::Server) {
    while let Some(incoming) = server.next().await {
        match incoming.request {
            Request::Stop => {
                incoming.answer(Reply::done());
                stop(&app);
            }
            Request::Reload => {
                let reply = restart_service(&app).map_or_else(Reply::failed, |()| Reply::done());
                incoming.answer(reply);
            }
            ref request => {
                let reply = match app.state::<AppState>().with(Service::handle) {
                    Ok(service) => control::answer(&service, Runner::App, request)
                        .await
                        .unwrap_or_else(|| Reply::failed("not handled")),
                    Err(e) => Reply::failed(e),
                };
                incoming.answer(reply);
            }
        }
    }
}

/// The one-time admin setups relaunch this program with admin rights and
/// one of these flags (Windows); they run and exit before anything else.
fn run_admin_flag() -> Option<i32> {
    #[cfg(windows)]
    {
        let flag = std::env::args().nth(1)?;
        let result = match flag.as_str() {
            "--install-virtual-display" => ib_host::vdd_setup::install(),
            "--remove-virtual-display" => ib_host::vdd_setup::remove(),
            _ => return None,
        };
        Some(match result {
            Ok(()) => 0,
            Err(e) => {
                tracing::error!("{flag}: {e:#}");
                1
            }
        })
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// The flag Inkbridge's login item starts it with: then it stays in the
/// menu bar (or the tray). Opened by hand, it shows its window.
const AT_LOGIN: &str = "--at-login";

/// Whether the window opens when Inkbridge starts with `args` (without
/// the program name) and `paired` tablets: when the user opened it, or
/// with nothing paired yet (the window opens on the pairing code).
fn window_at_start(mut args: impl Iterator<Item = String>, paired: usize) -> bool {
    paired == 0 || !args.any(|a| a == AT_LOGIN)
}

fn main() {
    // Before logging starts: these run with admin rights and leave the
    // app's log alone.
    if let Some(code) = run_admin_flag() {
        std::process::exit(code);
    }
    ib_host::logfile::init();
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            // Started again: show the running one instead.
            show_window(app);
        }))
        .plugin(
            tauri_plugin_autostart::Builder::new()
                .args([AT_LOGIN])
                .build(),
        )
        .plugin(tauri_plugin_notification::init())
        .manage(AppState {
            service: Mutex::new(None),
            tray: Mutex::new(None),
        })
        .invoke_handler(tauri::generate_handler![
            status,
            open_pairing,
            close_pairing,
            tablet_code,
            forget,
            advanced,
            set_autostart,
            set_adb,
            set_several_tablets,
            set_encoder,
            set_direct_capture,
            install_extra_screen,
            remove_extra_screen,
            fix_usb_routing,
            open_settings,
            restart_app,
            quit
        ])
        .on_window_event(|window, event| {
            // Closing the window keeps Inkbridge running in the tray.
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .setup(|app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            let server = tauri::async_runtime::block_on(claim_endpoint())
                .inspect_err(|e| tracing::error!("Inkbridge couldn't start: {e:#}"))?;
            SERVING.store(server.is_some(), Ordering::Relaxed);
            let service = start_service()
                .inspect_err(|e| tracing::error!("Inkbridge couldn't start: {e:#}"))?;
            if let Some(server) = server {
                tauri::async_runtime::spawn(answer_requests(app.handle().clone(), server));
            }
            let paired = tauri::async_runtime::block_on(service.host().paired_count());
            *app.state::<AppState>()
                .service
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(service);
            let tray = build_tray(app.handle())?;
            *app.state::<AppState>()
                .tray
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(tray);
            follow_status(app.handle().clone());
            {
                use tauri_plugin_autostart::ManagerExt;
                // A login item made before it passed `AT_LOGIN` gets it.
                let launcher = app.autolaunch();
                if launcher.is_enabled().unwrap_or(false)
                    && let Err(e) = launcher.enable()
                {
                    tracing::warn!("the login item wasn't updated: {e}");
                }
            }
            if window_at_start(std::env::args().skip(1), paired) {
                show_window(app.handle());
            }
            Ok(())
        })
        .build(tauri::generate_context!());
    match app {
        Ok(app) => app.run(|app, event| {
            // Quit stopped the host already; logging out or the OS ending
            // the app must end the session and remove the extra screen too.
            if matches!(event, RunEvent::ExitRequested { .. } | RunEvent::Exit) {
                stop_service(app);
            }
        }),
        Err(e) => tracing::error!("Inkbridge couldn't start: {e}"),
    }
}

#[cfg(test)]
mod tests {
    /// Regression: ticking "Several tablets at once" ran the host's restart
    /// on the main thread, outside the runtime, and the app aborted.
    #[test]
    fn the_host_can_be_started_from_a_thread_outside_the_runtime() {
        let started = std::thread::spawn(|| {
            // `tokio::spawn` panics outside a runtime, as the host's
            // start did.
            super::in_runtime(|| {
                tokio::spawn(async {});
                true
            })
        })
        .join()
        .expect("no panic outside the runtime");
        assert!(started);
    }

    use super::*;

    /// Turning USB through adb on without adb says why and changes nothing.
    #[test]
    fn adb_must_be_found_before_it_is_turned_on() {
        assert_eq!(adb_ready(None), Err(ib_host::adb::NOT_FOUND.to_owned()));
        assert_eq!(adb_ready(Some("/opt/homebrew/bin/adb".into())), Ok(()));
    }

    fn tablet(name: &str, n: u8, usb: bool) -> TabletStatus {
        TabletStatus {
            name: name.into(),
            fingerprint: ib_transport::Fingerprint([n; 32]),
            usb,
            tcp: false,
            display: None,
            keyboard: false,
        }
    }

    /// The tray names every connected tablet, and each one that connects
    /// is news once.
    #[test]
    fn the_tray_lists_every_tablet() {
        let one = HostStatus {
            tablets: vec![tablet("Pad", 1, true)],
            ..HostStatus::default()
        };
        assert_eq!(summary(&one), "Connected: Pad (USB)");
        let two = HostStatus {
            tablets: vec![tablet("Pad", 1, true), tablet("iPad", 2, false)],
            ..HostStatus::default()
        };
        assert_eq!(summary(&two), "Connected: Pad (USB), iPad (Wi-Fi)");
        assert_eq!(
            news(&HostStatus::default(), &one),
            ["Pad connected over USB."]
        );
        assert_eq!(news(&one, &two), ["iPad connected over Wi-Fi."]);
        assert_eq!(news(&two, &one), Vec::<String>::new());
        let pairing = HostStatus {
            pairing_open: true,
            ..one.clone()
        };
        assert_eq!(news(&pairing, &two), ["iPad is paired with this computer."]);
    }

    /// The host gets the app's "Several tablets at once": off, one tablet.
    #[test]
    fn several_tablets_reach_the_host() {
        let off = options_from(&settings::Settings::default());
        assert_eq!(off.max_sessions(), 1);
        let on = options_from(&settings::Settings {
            several_tablets: true,
            ..settings::Settings::default()
        });
        assert_eq!(on.max_sessions(), 2);
    }

    /// The app shows macOS's screen picker unless "Capture the screen
    /// without asking" is on (ADR-0020).
    #[test]
    fn direct_capture_reaches_the_host() {
        assert!(options_from(&settings::Settings::default()).screen_picked());
        let direct = options_from(&settings::Settings {
            direct_capture: true,
            ..settings::Settings::default()
        });
        assert!(!direct.screen_picked());
    }

    /// The chosen encoder reaches the host; none is automatic.
    #[test]
    fn the_chosen_encoder_reaches_the_host() {
        assert_eq!(options_from(&settings::Settings::default()).encoder, None);
        let chosen = options_from(&settings::Settings {
            encoder: Some("pci-8086-7d67".into()),
            ..settings::Settings::default()
        });
        assert_eq!(chosen.encoder.as_deref(), Some("pci-8086-7d67"));
        assert!(encoder_views().iter().any(|e| e.id == "cpu"));
    }

    /// Opened by hand, Inkbridge shows its window; started at login it
    /// stays in the menu bar, unless nothing is paired yet.
    #[test]
    fn the_window_opens_unless_started_at_login() {
        let args = |a: &[&str]| {
            a.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .into_iter()
        };
        assert!(window_at_start(args(&[]), 2));
        assert!(!window_at_start(args(&[AT_LOGIN]), 2));
        assert!(window_at_start(args(&[AT_LOGIN]), 0));
        assert!(window_at_start(args(&["-psn_0_12345"]), 1));
    }

    /// Exiting waits for the host to stop, but not forever.
    #[test]
    fn stopping_waits_a_bounded_time() {
        assert!(finishes_within(Duration::from_secs(5), || {}));
        assert!(!finishes_within(Duration::from_millis(20), || {
            std::thread::sleep(Duration::from_secs(1));
        }));
    }

    /// The tray's menu counts the problems; its tooltip gives each with
    /// its fix, cut where Windows would cut it.
    #[test]
    fn the_tray_shows_problems_with_their_fix() {
        let mut status = HostStatus::default();
        assert_eq!(summary(&status), "Waiting for your tablet");
        assert_eq!(
            tooltip(&status, usize::MAX),
            "Inkbridge: Waiting for your tablet"
        );
        status.problems = vec![
            HostProblem::accessibility(Runner::App),
            HostProblem::screen_capture("no display"),
        ];
        assert_eq!(summary(&status), "Waiting for your tablet · 2 problems");
        let full = tooltip(&status, usize::MAX);
        assert!(full.contains("\nThe pen can't move the pointer"), "{full}");
        assert!(
            full.contains("Allow Inkbridge in System Settings"),
            "{full}"
        );
        let cut = tooltip(&status, TOOLTIP_LIMIT);
        assert_eq!(cut.chars().count(), TOOLTIP_LIMIT);
        assert!(cut.ends_with('…'));
    }

    /// The window gets each problem with what can fix it: System Settings
    /// (macOS permissions) and starting Inkbridge again.
    #[test]
    fn the_window_offers_the_fixes_that_apply() {
        let recording = problem_view(&HostProblem::screen_recording(Runner::App));
        assert_eq!(recording.kind, "screen-recording");
        assert_eq!(recording.settings, cfg!(target_os = "macos"));
        assert!(recording.restart);
        assert!(!recording.fix.contains("terminal"));
        let capture = problem_view(&HostProblem::screen_capture("no display"));
        assert!(!capture.settings);
        assert!(!capture.restart);
        assert!(open_settings("screen-capture".into()).is_err());
        assert!(open_settings("https://example.com".into()).is_err());
    }
}

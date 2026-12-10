//! `inkbridge-host`: the host on the command line, for people and agents
//! (ADR-0016). The tray app runs the same [`crate::service::Service`].
//!
//! It runs the host in the terminal (the default) or in the background
//! (`--background`, what starts at login), and talks to the host that
//! runs, whoever runs it: `--status`, `--pair`, `--stop`, `--reload`,
//! `--list-paired`, `--forget`, `--tablet-code`. `--json` makes the output machine-readable;
//! `--help` lists everything. Exit codes: [`OK`], [`FAILED`], [`USAGE`],
//! [`NOT_RUNNING`].

use std::process::ExitCode;
use std::time::{Duration, Instant};

use ib_session::PairingStore;
use ib_transport::PairingOffer;
use serde::Serialize;
use serde_json::json;

use crate::control::{self, Endpoint, PairView, PairedView, Reply, Request, SendError, StatusView};
use crate::leftovers::LeftoverScreens;
use crate::service::{Service, ServiceOptions};
use crate::settings::{self, Settings};
use crate::{HostStatus, Runner, autostart, platform};

/// Done.
pub const OK: u8 = 0;
/// It failed; the reason is on stderr (or in the JSON).
pub const FAILED: u8 = 1;
/// The arguments are wrong.
pub const USAGE: u8 = 2;
/// `--status`: Inkbridge isn't running.
pub const NOT_RUNNING: u8 = 3;

/// What this run does.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum Action {
    /// Run the host in this terminal.
    #[default]
    Run,
    /// Run the host with no terminal output, logging to the log file.
    Background,
    /// Start the background host, detached, and return.
    Start,
    Status,
    Stop,
    Restart,
    Reload,
    /// Change settings (`--set`, repeatable), then show them.
    Set,
    Settings,
    InstallService,
    RemoveService,
    ListPaired,
    Forget(String),
    ListEncoders,
    TabletCode(String),
}

#[derive(Debug, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent flags, as given on the command line"
)]
struct Args {
    action: Action,
    json: bool,
    port: Option<u16>,
    force_pairing: bool,
    /// `--pair` with a running host: return once the code is shown.
    no_wait: bool,
    fake_sink: bool,
    /// Display to show, numbered from 1 as `--list-displays` prints them.
    display: Option<usize>,
    /// Advanced: keep `adb reverse` set up so a tablet on a USB cable
    /// connects through it.
    adb: bool,
    /// Several tablets at once, up to this many.
    several_tablets: Option<usize>,
    /// Advanced: the encode device (`--list-encoders`) or `auto`; `None`
    /// leaves the setting.
    encoder: Option<String>,
    /// `--set key=value`, in order.
    sets: Vec<(String, String)>,
}

impl Args {
    /// A command of its own (`--status`, …); refuses a second one.
    fn command(&mut self, action: Action) -> anyhow::Result<()> {
        anyhow::ensure!(
            matches!(self.action, Action::Run) || self.action == action,
            "{action:?} and {:?} can't be combined",
            self.action
        );
        self.action = action;
        Ok(())
    }

    /// What the host starts with: the settings, and these flags over them.
    fn options(&self, settings: &Settings, runner: Runner) -> ServiceOptions {
        let mut o = settings::options(settings, runner);
        if let Some(port) = self.port {
            o.port = port;
        }
        o.display = self.display;
        o.fake_sink = self.fake_sink;
        o.adb |= self.adb;
        if let Some(n) = self.several_tablets {
            o.several_tablets = true;
            o.max_tablets = n;
        }
        if let Some(encoder) = &self.encoder {
            o.encoder = Some(encoder.clone()).filter(|id| id != "auto");
        }
        o
    }
}

fn value(it: &mut impl Iterator<Item = String>, what: &str) -> anyhow::Result<String> {
    it.next().ok_or_else(|| anyhow::anyhow!("{what}"))
}

/// The arguments in `it`; the setup commands that need nothing else
/// (`--list-displays`, `--fix-usb-routing`, …) run here and exit.
fn parse(mut it: impl Iterator<Item = String>) -> anyhow::Result<Args> {
    let mut args = Args::default();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--port" => args.port = Some(value(&mut it, "--port needs a value")?.parse()?),
            "--pair" => args.force_pairing = true,
            "--no-wait" => args.no_wait = true,
            "--json" => args.json = true,
            "--several-tablets" => {
                args.several_tablets = Some(
                    args.several_tablets
                        .unwrap_or(crate::service::DEFAULT_MAX_TABLETS),
                );
            }
            "--max-tablets" => {
                let n: usize = value(&mut it, "--max-tablets needs a number")?.parse()?;
                anyhow::ensure!(n >= 1, "--max-tablets needs at least 1");
                args.several_tablets = Some(n);
            }
            "--adb" => args.adb = true,
            "--display" => {
                args.display = Some(value(&mut it, "--display needs a number")?.parse()?);
            }
            "--extend" => {
                anyhow::ensure!(
                    platform::extend_supported(),
                    "the tablet as an extra screen needs macOS, or on Windows the virtual display driver (`--install-virtual-display`)"
                );
                platform::set_extend_by_default(true);
            }
            "--sharp" => platform::set_sharp_by_default(true),
            "--encoder" => {
                let id = value(
                    &mut it,
                    "--encoder needs an id from --list-encoders, or auto",
                )?;
                args.encoder = Some(id);
            }
            "--fake-sink" => args.fake_sink = true,
            "--background" => args.command(Action::Background)?,
            "--start" => args.command(Action::Start)?,
            "--status" => args.command(Action::Status)?,
            "--stop" => args.command(Action::Stop)?,
            "--restart" => args.command(Action::Restart)?,
            "--reload" => args.command(Action::Reload)?,
            "--settings" => args.command(Action::Settings)?,
            "--set" => {
                let pair = value(&mut it, "--set needs key=value; see --settings")?;
                let (key, val) = pair
                    .split_once('=')
                    .ok_or_else(|| anyhow::anyhow!("--set needs key=value, not {pair}"))?;
                args.sets
                    .push((key.trim().to_owned(), val.trim().to_owned()));
                args.command(Action::Set)?;
            }
            "--install-service" => args.command(Action::InstallService)?,
            "--remove-service" => args.command(Action::RemoveService)?,
            "--list-paired" => args.command(Action::ListPaired)?,
            "--forget" => {
                let which = value(
                    &mut it,
                    "--forget needs a number from --list-paired, a fingerprint, or all",
                )?;
                args.command(Action::Forget(which))?;
            }
            "--list-encoders" => args.command(Action::ListEncoders)?,
            "--tablet-code" => {
                let code = value(&mut it, "--tablet-code needs the code the tablet shows")?;
                args.command(Action::TabletCode(code))?;
            }
            "-h" | "--help" => {
                print_help();
                std::process::exit(0);
            }
            other => {
                run_setup(other, &mut it);
                anyhow::bail!("unknown argument: {other} (see --help)");
            }
        }
    }
    Ok(args)
}

/// The commands that need nothing else (`--list-displays`, the one-time
/// setups): runs `arg` if it is one, and exits.
fn run_setup(arg: &str, it: &mut impl Iterator<Item = String>) {
    match arg {
        "--list-displays" => print_and_exit(&format!("{}\n", platform::describe_displays())),
        #[cfg(windows)]
        "--install-virtual-display" => std::process::exit(report(
            crate::vdd_setup::check_platform().and_then(|()| crate::vdd_setup::install()),
        )),
        #[cfg(windows)]
        "--detach-virtual-display" => std::process::exit(report(
            ib_capture::detach_virtual_monitor().map_err(Into::into),
        )),
        #[cfg(windows)]
        "--remove-virtual-display" => std::process::exit(report(crate::vdd_setup::remove())),
        #[cfg(windows)]
        "--add-to-path" => std::process::exit(report(crate::user_path::add().map(|added| {
            println!(
                "{}",
                if added {
                    "inkbridge-host is now on your PATH in new terminals."
                } else {
                    "inkbridge-host is on your PATH already."
                }
            );
        }))),
        #[cfg(windows)]
        "--remove-from-path" => std::process::exit(report(crate::user_path::remove().map(drop))),
        "--fix-usb-routing" => std::process::exit(run_routing(true)),
        "--undo-usb-routing" => std::process::exit(run_routing(false)),
        #[cfg(all(target_os = "linux", feature = "wayland", feature = "vaapi"))]
        "--self-test" => {
            let report = it
                .next()
                .map_or_else(|| "inkbridge-selftest.txt".into(), std::path::PathBuf::from);
            // Own thread: the portal blocks while the desktop's dialog is open.
            let code = std::thread::spawn(move || crate::selftest::run(&report))
                .join()
                .map_err(|_| anyhow::anyhow!("self-test panicked"))
                .and_then(|r| r);
            std::process::exit(code.unwrap_or_else(|e| {
                eprintln!("{e:#}");
                1
            }));
        }
        "--setup-uinput" => std::process::exit(run_uinput(true)),
        "--remove-uinput-setup" => std::process::exit(run_uinput(false)),
        _ => {}
    }
    // Only some setups read further arguments.
    let _ = it;
}

/// Prints `text` (a listing) and exits.
fn print_and_exit(text: &str) -> ! {
    print!("{text}");
    std::process::exit(0)
}

fn print_help() {
    println!(
        "Inkbridge host {version}: the pen tablet as a pen display.

Run:
  inkbridge-host [--pair] [flags]     run the host in this terminal (Ctrl+C stops it)
  inkbridge-host --background         run it with no output, logging to inkbridge.log
  inkbridge-host --start              start the background host and return
  inkbridge-host --install-service    start it in the background at every login (and now); no admin
  inkbridge-host --remove-service     stop starting it at login (and stop the background host)

The running host (the app's, a terminal's or the background one):
  inkbridge-host --status             is it running, which tablets, problems and fixes (exit 3: not running)
  inkbridge-host --pair [--no-wait]   show a pairing code; waits until a tablet pairs
  inkbridge-host --stop | --restart   stop it; stop it and start the background host
  inkbridge-host --reload             restart it with the current settings
  inkbridge-host --list-paired        the paired tablets (forgotten after 90 days unused)
  inkbridge-host --forget N|FP|all    unpair tablet N of --list-paired (or by fingerprint)
  inkbridge-host --tablet-code CODE   connect to the tablet showing CODE (it can't reach this computer);
                                      a tablet not yet paired needs --pair open first

Settings (settings.json, shared with the app; a running host takes them at once):
  inkbridge-host --settings           show them
  inkbridge-host --set KEY=VALUE      change one (repeatable), e.g. --set several_tablets=true

Add --json to any of the above for machine-readable output.

Flags for a run in a terminal (over the settings, for this run only):
  --port N  --display N  --adb  --several-tablets  --max-tablets N  --encoder ID|auto  --fake-sink
  --extend [--sharp]                  macOS: the tablet as an extra screen; --sharp: pixel for pixel

Lists:
  inkbridge-host --list-displays      number the connected displays for --display
  inkbridge-host --list-encoders      the video encoders (GPUs and the CPU) for --encoder

One-time setups (those that change the system ask for admin once):
  inkbridge-host --install-virtual-display  Windows: let the tablet be an extra screen (third-party driver)
  inkbridge-host --remove-virtual-display   Windows: undo it
  inkbridge-host --detach-virtual-display   Windows: take the virtual monitor off the desktop
  inkbridge-host --add-to-path        Windows: put inkbridge-host on your PATH (no admin; the installer does it)
  inkbridge-host --remove-from-path   Windows: undo --add-to-path
  inkbridge-host --fix-usb-routing    keep internet traffic off USB-tethered tablets
  inkbridge-host --undo-usb-routing   restore Windows' automatic routing for them
  inkbridge-host --setup-uinput       Linux: pen pressure via a virtual tablet
  inkbridge-host --remove-uinput-setup  Linux: undo --setup-uinput
  inkbridge-host --self-test [REPORT]  Linux: check encoder, screen sharing and pointer

Exit codes: 0 done, 1 failed, 2 wrong arguments, 3 not running (--status).
Setting up with an agent: docs/agents.md.",
        version = env!("CARGO_PKG_VERSION")
    );
}

/// Prints an error, if any; the exit code for it.
#[cfg_attr(not(windows), allow(dead_code))]
fn report(result: anyhow::Result<()>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e:#}");
            1
        }
    }
}

fn run_uinput(enable: bool) -> i32 {
    match platform::set_uinput_access(enable) {
        Ok(()) if enable => {
            println!(
                "Done. Log out and back in once (or replug nothing: usually immediate); pen pressure is now available."
            );
            0
        }
        Ok(()) => {
            println!("Removed. Inkbridge falls back to features that need no special access.");
            0
        }
        Err(e) => {
            eprintln!("{e:#}");
            1
        }
    }
}

fn run_routing(fix: bool) -> i32 {
    match platform::set_usb_routing(fix) {
        Ok(()) => {
            println!(
                "{}",
                if fix {
                    "Done: USB-tethered tablets no longer carry this PC's internet traffic. Undo with --undo-usb-routing."
                } else {
                    "Done: Windows chooses routes for USB-tethered tablets automatically again."
                }
            );
            0
        }
        Err(e) => {
            eprintln!("Could not change routing: {e:#}");
            1
        }
    }
}

/// The program's entry: `inkbridge-host`, and on Windows the console-less
/// `inkbridge-hostw`, which runs in the background when given nothing.
pub fn main(background_by_default: bool) -> ExitCode {
    let given: Vec<String> = std::env::args().skip(1).collect();
    let args = if given.is_empty() && background_by_default {
        Ok(Args {
            action: Action::Background,
            ..Args::default()
        })
    } else {
        parse(given.into_iter())
    };
    let args = match args {
        Ok(args) => args,
        Err(e) => {
            eprintln!("{e:#}");
            return ExitCode::from(USAGE);
        }
    };
    if args.action == Action::Background {
        crate::logfile::init();
    } else {
        // stderr: stdout is for what was asked, e.g. JSON.
        tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
            )
            .with_writer(std::io::stderr)
            .init();
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(FAILED);
        }
    };
    ExitCode::from(runtime.block_on(run(args)))
}

async fn run(args: Args) -> u8 {
    let json = args.json;
    let result = match args.action.clone() {
        Action::Run => run_host(args, Runner::Cli).await,
        Action::Background => run_host(args, Runner::Background).await,
        Action::Start => start(json).await,
        Action::Status => status(json).await,
        Action::Stop => stop(json).await,
        Action::Restart => restart(json).await,
        Action::Reload => reload(json).await,
        Action::Set => set(&args.sets, json).await,
        Action::Settings => show_settings(json),
        Action::InstallService => install_service(json).await,
        Action::RemoveService => remove_service(json).await,
        Action::ListPaired => list_paired(json).await,
        Action::Forget(which) => forget(&which, json).await,
        Action::ListEncoders => Ok(list_encoders(json)),
        Action::TabletCode(code) => tablet_code(&code, json).await,
    };
    result.unwrap_or_else(|e| {
        if json {
            println!("{}", json!({ "ok": false, "error": format!("{e:#}") }));
        } else {
            eprintln!("{e:#}");
        }
        FAILED
    })
}

/// Prints `value` as JSON, or `text` for people.
fn output(json: bool, value: &impl Serialize, text: impl FnOnce() -> String) {
    if json {
        match serde_json::to_string(value) {
            Ok(s) => println!("{s}"),
            Err(e) => eprintln!("{e}"),
        }
    } else {
        println!("{}", text());
    }
}

async fn ask(request: Request) -> Result<Reply, SendError> {
    control::send(&Endpoint::for_user(), request).await
}

/// The running host's status, if one runs.
async fn running() -> Option<StatusView> {
    ask(Request::Status).await.ok()?.into_data().ok()
}

/// Waits up to `limit` for `done`, checking every 200 ms.
async fn wait_for<F: Future<Output = bool>>(limit: Duration, mut done: impl FnMut() -> F) -> bool {
    let start = Instant::now();
    while start.elapsed() < limit {
        if done().await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    done().await
}

fn runner_text(runner: &str) -> &'static str {
    match runner {
        "app" => "in the Inkbridge app",
        "background" => "in the background",
        _ => "in a terminal",
    }
}

/// Resolves on Ctrl+C, or when the service manager stops the host.
async fn terminated() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn next_request(server: &mut Option<control::Server>) -> Option<control::Incoming> {
    match server {
        Some(s) => s.next().await,
        None => std::future::pending().await,
    }
}

/// Why the host stopped serving.
enum Ended {
    Stopped,
    /// Reload: start again, then answer this request.
    Reload(control::Incoming),
}

/// Runs the host until stopped: in this terminal ([`Runner::Cli`]) or in
/// the background. Serves the control endpoint meanwhile.
async fn run_host(args: Args, runner: Runner) -> anyhow::Result<u8> {
    let endpoint = Endpoint::for_user();
    let mut server = match control::serve(&endpoint).await {
        Ok(server) => Some(server),
        Err(control::ServeError::AlreadyRunning) => {
            if runner == Runner::Background {
                tracing::info!("Inkbridge is already running; this one leaves");
                return Ok(OK);
            }
            if args.force_pairing {
                return pair_with_running(args.json, !args.no_wait).await;
            }
            let who = running().await.map_or_else(String::new, |s| {
                format!(" ({}, pid {})", runner_text(&s.runner), s.pid)
            });
            anyhow::bail!(
                "Inkbridge is already running{who}. Use inkbridge-host --status, --pair or --stop."
            );
        }
        Err(e) => {
            tracing::warn!(
                "{e}; --status, --pair and --stop can't reach this host ({})",
                endpoint.describe()
            );
            None
        }
    };
    let mut pending: Option<control::Incoming> = None;
    let mut first = true;
    loop {
        let options = ServiceOptions {
            // The only host: it may clean up after a crashed one.
            leftover_screens: LeftoverScreens::serving(server.is_some()),
            ..args.options(&settings::load(), runner)
        };
        let service = match Service::start(&options) {
            Ok(service) => service,
            Err(e) => {
                if let Some(incoming) = pending.take() {
                    incoming.answer(Reply::failed(format!("{e:#}")));
                }
                return Err(e);
            }
        };
        if let Some(incoming) = pending.take() {
            incoming.answer(Reply::done());
        }
        if first && runner == Runner::Cli {
            first = false;
            if args.force_pairing || service.host().paired_count().await == 0 {
                let offer = service.open_pairing().await?;
                let blocked = crate::firewall::incoming_blocked_now().await;
                if args.json {
                    print_pairing_json(&offer, service.config_dir(), service.name(), blocked);
                } else {
                    show_offer(&offer, service.config_dir(), service.name(), blocked);
                }
            } else {
                println!("Tablets already paired; run with --pair to pair another one.");
            }
        }
        let ended = serve(&service, runner, &mut server).await;
        service.shutdown();
        match ended {
            Ended::Stopped => return Ok(OK),
            Ended::Reload(incoming) => {
                tracing::info!("restarting with the current settings");
                pending = Some(incoming);
            }
        }
    }
}

/// `--pair --json`: the code, how long it works, and a page with the QR
/// code to show the person (written, not opened: the agent decides).
fn print_pairing_json(
    offer: &PairingOffer,
    dir: &std::path::Path,
    host_name: &str,
    incoming_blocked: Option<bool>,
) {
    let page = crate::pairing_page::write(dir, offer, host_name)
        .inspect_err(|e| tracing::warn!("could not write the pairing page: {e:#}"))
        .ok();
    output(
        true,
        &json!({
            "code": offer.to_uri(),
            "expires_in_s": crate::server::PAIRING_VALID.as_secs(),
            "incoming_blocked": incoming_blocked,
            "qr_page": page,
        }),
        String::new,
    );
}

/// Follows `service` and answers requests until it should stop or restart.
async fn serve(service: &Service, runner: Runner, server: &mut Option<control::Server>) -> Ended {
    let mut status = service.status();
    let mut last = HostStatus::default();
    loop {
        let now = status.borrow_and_update().clone();
        if runner == Runner::Cli {
            if last.pairing_open && !now.pairing_open && now.tablet().is_some() {
                println!("Paired. Pairing is now closed.");
            }
            print_problems(&last, &now);
        } else {
            for line in new_problems(&last, &now) {
                tracing::warn!("{line}");
            }
        }
        last = now;
        tokio::select! {
            changed = status.changed() => {
                if changed.is_err() {
                    return Ended::Stopped;
                }
            }
            () = terminated() => {
                if runner == Runner::Cli {
                    println!("Shutting down.");
                }
                return Ended::Stopped;
            }
            Some(incoming) = next_request(server) => match incoming.request {
                Request::Stop => {
                    tracing::info!("stopping, as asked");
                    incoming.answer(Reply::done());
                    return Ended::Stopped;
                }
                Request::Reload => return Ended::Reload(incoming),
                ref request => {
                    let reply = control::answer(&service.handle(), runner, request)
                        .await
                        .unwrap_or_else(|| Reply::failed("not handled"));
                    incoming.answer(reply);
                }
            },
        }
    }
}

fn show_offer(
    offer: &PairingOffer,
    dir: &std::path::Path,
    host_name: &str,
    incoming_blocked: Option<bool>,
) {
    let uri = offer.to_uri();
    match qrcode::QrCode::new(uri.as_bytes()) {
        Ok(code) => {
            let art = code
                .render::<qrcode::render::unicode::Dense1x2>()
                .quiet_zone(true)
                .build();
            println!("\nScan with the Inkbridge tablet app to pair:\n{art}");
        }
        Err(e) => tracing::warn!("could not render QR code: {e}"),
    }
    println!(
        "Pairing code: {uri}\nIt works once, for the next {} minutes; run with --pair for a new one.\n",
        crate::server::PAIRING_VALID.as_secs() / 60
    );
    if incoming_blocked == Some(true) {
        println!(
            "{} Type it with: inkbridge-host --tablet-code CODE\n",
            crate::firewall::BLOCKED_HINT
        );
    }
    // A real image scans far more reliably than terminal characters.
    match crate::pairing_page::write(dir, offer, host_name) {
        Ok(page) => {
            if let Err(e) = crate::pairing_page::open(&page) {
                tracing::warn!("could not open {}: {e}", page.display());
            }
            println!(
                "The QR code is also open in your browser: {}",
                page.display()
            );
        }
        Err(e) => tracing::warn!("could not write the pairing page: {e}"),
    }
}

/// `--pair` with a host running: its code, then (with `wait`) the tablet
/// that pairs.
async fn pair_with_running(json: bool, wait: bool) -> anyhow::Result<u8> {
    let host: StatusView = ask(Request::Status).await?.into_data()?;
    let before: Vec<PairedView> = ask(Request::Paired).await?.into_data()?;
    let view: PairView = ask(Request::Pair).await?.into_data()?;
    let offer = PairingOffer::parse(&view.code)?;
    if json {
        print_pairing_json(
            &offer,
            std::path::Path::new(&host.config_dir),
            &host.computer,
            view.incoming_blocked,
        );
    } else {
        show_offer(
            &offer,
            std::path::Path::new(&host.config_dir),
            &host.computer,
            view.incoming_blocked,
        );
        if wait {
            println!("Waiting for a tablet to pair (Ctrl+C stops waiting)…");
        }
    }
    if !wait {
        return Ok(OK);
    }
    let deadline = Instant::now() + Duration::from_secs(view.expires_in_s + 5);
    let mut paired = None;
    while paired.is_none() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let Ok(now) = ask(Request::Paired).await else {
            break; // the host stopped
        };
        let now: Vec<PairedView> = now.into_data()?;
        paired = now
            .into_iter()
            .find(|d| !before.iter().any(|b| b.fingerprint == d.fingerprint));
    }
    if let Some(tablet) = paired {
        output(json, &json!({ "paired": tablet }), || {
            format!("Paired: {}.", tablet.name)
        });
        return Ok(OK);
    }
    output(json, &json!({ "paired": null }), || {
        "No tablet paired; the code has expired or the host stopped.".into()
    });
    Ok(FAILED)
}

async fn status(json: bool) -> anyhow::Result<u8> {
    let login = autostart::installed();
    match ask(Request::Status).await {
        Ok(reply) => {
            let host: StatusView = reply.into_data()?;
            output(
                json,
                &json!({ "running": true, "host": host, "start_at_login": login }),
                || status_text(&host, login.as_ref()),
            );
            Ok(OK)
        }
        Err(SendError::NotRunning) => {
            output(
                json,
                &json!({ "running": false, "start_at_login": login }),
                || {
                    format!(
                        "Inkbridge isn't running. Start it with inkbridge-host --start.\n{}",
                        login_text(login.as_ref())
                    )
                },
            );
            Ok(NOT_RUNNING)
        }
        Err(e) => Err(e.into()),
    }
}

fn login_text(login: Option<&autostart::Installed>) -> String {
    match login {
        Some(i) => format!("Starts in the background at login ({}).", i.place),
        None => "Doesn't start in the background at login (--install-service).".into(),
    }
}

fn status_text(s: &StatusView, login: Option<&autostart::Installed>) -> String {
    use std::fmt::Write;
    let mut out = format!(
        "Inkbridge {} is running {} (pid {}) on {}, port {}.\n",
        s.version,
        runner_text(&s.runner),
        s.pid,
        s.computer,
        s.port
    );
    if s.tablets.is_empty() {
        out.push_str("No tablet connected.\n");
    }
    for t in &s.tablets {
        let _ = writeln!(
            out,
            "Connected: {} over {} ({}), showing {}; its keyboard {}.",
            t.name,
            if t.link == "usb" { "USB" } else { "Wi-Fi" },
            t.transport.to_uppercase(),
            t.display.as_deref().unwrap_or("the main display"),
            if t.keyboard {
                "types here"
            } else {
                "doesn't reach this computer"
            }
        );
    }
    let _ = writeln!(
        out,
        "Paired tablets: {}. Pairing is {}.",
        s.paired,
        if s.pairing_open { "open" } else { "closed" }
    );
    for p in &s.problems {
        let _ = writeln!(out, "Problem: {}\n  Fix: {}", p.summary, p.fix);
    }
    let _ = writeln!(out, "{}", login_text(login));
    let _ = write!(out, "Settings and log: {}", s.config_dir);
    out
}

/// `--start`: the background host, unless one runs.
async fn start(json: bool) -> anyhow::Result<u8> {
    if running().await.is_none() {
        autostart::start_background()?;
        if !wait_for(Duration::from_secs(15), || async {
            running().await.is_some()
        })
        .await
        {
            anyhow::bail!(
                "the background host started but doesn't answer; see {}",
                crate::storage::config_dir()
                    .join(crate::logfile::NAME)
                    .display()
            );
        }
    }
    status(json).await
}

async fn stopped() -> bool {
    matches!(ask(Request::Status).await, Err(SendError::NotRunning))
}

async fn stop(json: bool) -> anyhow::Result<u8> {
    match ask(Request::Stop).await {
        Ok(reply) => {
            reply.into_data::<serde_json::Value>()?;
            if !wait_for(Duration::from_secs(10), stopped).await {
                anyhow::bail!("Inkbridge was asked to stop but still runs");
            }
            output(json, &json!({ "ok": true, "was_running": true }), || {
                "Stopped.".into()
            });
        }
        Err(SendError::NotRunning) => {
            output(json, &json!({ "ok": true, "was_running": false }), || {
                "Inkbridge isn't running.".into()
            });
        }
        Err(e) => return Err(e.into()),
    }
    Ok(OK)
}

async fn restart(json: bool) -> anyhow::Result<u8> {
    if !stopped().await {
        ask(Request::Stop).await?.into_data::<serde_json::Value>()?;
        anyhow::ensure!(
            wait_for(Duration::from_secs(10), stopped).await,
            "Inkbridge was asked to stop but still runs"
        );
    }
    start(json).await
}

async fn reload(json: bool) -> anyhow::Result<u8> {
    match ask(Request::Reload).await {
        Ok(reply) => {
            reply.into_data::<serde_json::Value>()?;
            output(json, &json!({ "ok": true, "was_running": true }), || {
                "Inkbridge restarted with the current settings.".into()
            });
        }
        Err(SendError::NotRunning) => {
            output(json, &json!({ "ok": true, "was_running": false }), || {
                "Inkbridge isn't running; the settings apply when it starts.".into()
            });
        }
        Err(e) => return Err(e.into()),
    }
    Ok(OK)
}

async fn set(sets: &[(String, String)], json: bool) -> anyhow::Result<u8> {
    let mut s = settings::load();
    for (key, value) in sets {
        s = settings::with(&s, key, value).map_err(anyhow::Error::msg)?;
    }
    settings::save(&s)?;
    let applied = match ask(Request::Reload).await {
        Ok(reply) => {
            reply.into_data::<serde_json::Value>()?;
            true
        }
        Err(SendError::NotRunning) => false,
        Err(e) => return Err(e.into()),
    };
    output(
        json,
        &json!({ "ok": true, "settings": s, "applied_to_running_host": applied }),
        || {
            format!(
                "{}\n{}",
                serde_json::to_string_pretty(&s).unwrap_or_default(),
                if applied {
                    "The running host restarted with them."
                } else {
                    "Saved; they apply when Inkbridge starts."
                }
            )
        },
    );
    Ok(OK)
}

fn show_settings(json: bool) -> anyhow::Result<u8> {
    let s = settings::load();
    if json {
        output(true, &s, String::new);
    } else {
        println!(
            "{}\n(in {}; change with --set KEY=VALUE)",
            serde_json::to_string_pretty(&s)?,
            settings::path_in(&crate::storage::config_dir()).display()
        );
    }
    Ok(OK)
}

async fn install_service(json: bool) -> anyhow::Result<u8> {
    let installed = autostart::install()?;
    // launchd and systemd start it themselves; elsewhere start it now.
    if !wait_for(Duration::from_secs(3), || async {
        running().await.is_some()
    })
    .await
    {
        autostart::start_background()?;
        wait_for(Duration::from_secs(15), || async {
            running().await.is_some()
        })
        .await;
    }
    let host = running().await;
    output(
        json,
        &json!({ "ok": true, "start_at_login": installed, "host": host }),
        || {
            format!(
                "Inkbridge now starts in the background at login ({}).\n{}",
                installed.place,
                host.as_ref().map_or_else(
                    || "It doesn't answer yet; check with inkbridge-host --status.".into(),
                    |h| format!("Running {} (pid {}).", runner_text(&h.runner), h.pid)
                )
            )
        },
    );
    Ok(OK)
}

async fn remove_service(json: bool) -> anyhow::Result<u8> {
    autostart::remove()?;
    let stopped_it = match running().await {
        Some(host) if host.runner == "background" => {
            ask(Request::Stop).await?.into_data::<serde_json::Value>()?;
            wait_for(Duration::from_secs(10), stopped).await
        }
        _ => false,
    };
    output(json, &json!({ "ok": true, "stopped": stopped_it }), || {
        if stopped_it {
            "Inkbridge no longer starts at login, and the background host is stopped.".into()
        } else {
            "Inkbridge no longer starts in the background at login.".into()
        }
    });
    Ok(OK)
}

fn paired_store() -> anyhow::Result<PairingStore> {
    Ok(PairingStore::load(
        &crate::storage::config_dir().join("paired-devices.txt"),
    )?)
}

fn days_ago(last_used: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    match now.saturating_sub(last_used) / (24 * 60 * 60) {
        0 => "today".to_owned(),
        1 => "yesterday".to_owned(),
        n => format!("{n} days ago"),
    }
}

/// The paired tablets, from the running host or else from the file.
async fn list_paired(json: bool) -> anyhow::Result<u8> {
    let paired: Vec<PairedView> = match ask(Request::Paired).await {
        Ok(reply) => reply.into_data()?,
        Err(SendError::NotRunning) => control::paired_views(paired_store()?.devices()),
        Err(e) => return Err(e.into()),
    };
    output(json, &paired, || {
        if paired.is_empty() {
            return "No paired tablets.".into();
        }
        paired
            .iter()
            .map(|d| {
                format!(
                    "{}: {} (last used {})",
                    d.number,
                    d.name,
                    days_ago(d.last_used)
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    });
    Ok(OK)
}

/// Unpairs through the running host, or else in the file.
async fn forget(which: &str, json: bool) -> anyhow::Result<u8> {
    let names: Vec<String> = match ask(Request::Forget {
        which: which.to_owned(),
    })
    .await
    {
        Ok(reply) => reply.into_data()?,
        Err(SendError::NotRunning) => {
            let mut store = paired_store()?;
            let devices =
                control::which_tablets(store.devices(), which).map_err(anyhow::Error::msg)?;
            for d in &devices {
                store.remove(d.fingerprint)?;
            }
            devices.into_iter().map(|d| d.name).collect()
        }
        Err(e) => return Err(e.into()),
    };
    output(json, &json!({ "ok": true, "forgot": names }), || {
        format!(
            "Forgot {}. It needs a pairing code to connect again.",
            names.join(", ")
        )
    });
    Ok(OK)
}

/// Has the running host dial the tablet showing `code`.
async fn tablet_code(code: &str, json: bool) -> anyhow::Result<u8> {
    ib_protocol::tablet_code::parse(code).map_err(|e| anyhow::anyhow!("{e}"))?;
    let reply = match ask(Request::TabletCode {
        code: code.to_owned(),
    })
    .await
    {
        Ok(reply) => reply,
        Err(SendError::NotRunning) => {
            output(
                json,
                &json!({ "ok": false, "error": "not running" }),
                || {
                    "Inkbridge isn't running: start it (inkbridge-host --start), then show a pairing code \
                 (--pair --no-wait) for a new tablet."
                    .into()
                },
            );
            return Ok(NOT_RUNNING);
        }
        Err(e) => return Err(e.into()),
    };
    reply.into_data::<serde_json::Value>()?;
    output(json, &json!({ "ok": true }), || {
        "Connected to the tablet: it pairs or starts its session now.".to_owned()
    });
    Ok(OK)
}

fn list_encoders(json: bool) -> u8 {
    if json {
        let list: Vec<_> = crate::video::encoders()
            .into_iter()
            .map(|e| {
                json!({
                    "id": e.device.id,
                    "name": e.device.name,
                    "backend": e.backend,
                    "vendor": e.device.vendor,
                    "hardware": e.device.hardware,
                })
            })
            .collect();
        output(true, &list, String::new);
    } else {
        print!("{}", crate::video::describe_encoders());
    }
    OK
}

/// Prints the problems in `now` that weren't in `before`, with their fix.
fn print_problems(before: &HostStatus, now: &HostStatus) {
    for line in new_problems(before, now) {
        println!("{line}");
    }
}

/// What [`print_problems`] prints: a problem and its fix, for each new one.
fn new_problems(before: &HostStatus, now: &HostStatus) -> Vec<String> {
    now.problems
        .iter()
        .filter(|p| !before.problems.contains(p))
        .map(|p| format!("Problem: {}\n  Fix: {}", p.summary, p.fix))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HostProblem;

    fn parsed(a: &[&str]) -> anyhow::Result<Args> {
        parse(a.iter().map(|s| (*s).to_owned()))
    }

    /// "Several tablets at once" is off unless asked for; on, it allows two
    /// tablets, or the number given.
    #[test]
    fn several_tablets_are_asked_for_on_the_command_line() {
        assert_eq!(parsed(&[]).unwrap().several_tablets, None);
        assert_eq!(
            parsed(&["--several-tablets"]).unwrap().several_tablets,
            Some(2)
        );
        assert_eq!(
            parsed(&["--max-tablets", "3", "--several-tablets"])
                .unwrap()
                .several_tablets,
            Some(3)
        );
        assert!(parsed(&["--max-tablets", "0"]).is_err());
        assert!(parsed(&["--max-tablets"]).is_err());
    }

    #[test]
    fn the_encoder_is_chosen_on_the_command_line() {
        assert_eq!(parsed(&[]).unwrap().encoder, None);
        let chosen = |a: &[&str]| {
            parsed(a)
                .unwrap()
                .options(&Settings::default(), Runner::Cli)
        };
        assert_eq!(
            chosen(&["--encoder", "pci-8086-a7a0"]).encoder.as_deref(),
            Some("pci-8086-a7a0")
        );
        assert_eq!(chosen(&["--encoder", "auto"]).encoder, None);
        assert!(parsed(&["--encoder"]).is_err());
    }

    /// Flags change one run; what they leave out comes from the settings.
    #[test]
    fn flags_override_the_settings_for_one_run() {
        let saved = Settings {
            adb: true,
            encoder: Some("pci-10de-2d05".into()),
            ..Settings::default()
        };
        let o = parsed(&[]).unwrap().options(&saved, Runner::Cli);
        assert!(o.adb);
        assert_eq!(o.encoder.as_deref(), Some("pci-10de-2d05"));
        assert!(!o.several_tablets);
        let o = parsed(&["--encoder", "auto", "--max-tablets", "3"])
            .unwrap()
            .options(&saved, Runner::Background);
        assert_eq!(o.encoder, None);
        assert!(o.several_tablets);
        assert_eq!(o.max_tablets, 3);
        assert_eq!(o.runner, Runner::Background);
    }

    #[test]
    fn the_commands_for_the_running_host_are_parsed() {
        assert_eq!(
            parsed(&["--status", "--json"]).unwrap().action,
            Action::Status
        );
        assert!(parsed(&["--status", "--json"]).unwrap().json);
        assert_eq!(
            parsed(&["--forget", "2"]).unwrap().action,
            Action::Forget("2".into())
        );
        assert_eq!(
            parsed(&["--tablet-code", "K7Q4-MZP2"]).unwrap().action,
            Action::TabletCode("K7Q4-MZP2".into())
        );
        let set = parsed(&["--set", "adb=true", "--set", "max_tablets = 3"]).unwrap();
        assert_eq!(set.action, Action::Set);
        assert_eq!(
            set.sets,
            [
                ("adb".to_owned(), "true".to_owned()),
                ("max_tablets".to_owned(), "3".to_owned())
            ]
        );
        assert!(parsed(&["--set", "adb"]).is_err());
        assert!(
            parsed(&["--status", "--stop"]).is_err(),
            "one command at a time"
        );
        assert!(parsed(&["--frobnicate"]).is_err());
        let pair = parsed(&["--pair", "--no-wait", "--json"]).unwrap();
        assert_eq!(pair.action, Action::Run);
        assert!(pair.force_pairing && pair.no_wait && pair.json);
    }

    #[test]
    fn the_status_text_says_who_runs_it_and_how_to_fix_problems() {
        let status = HostStatus {
            problems: vec![HostProblem::accessibility(Runner::Background)],
            ..HostStatus::default()
        };
        let view = control::status_view(
            &status,
            Runner::Background,
            "pc",
            47_000,
            std::path::Path::new("/cfg"),
            1,
        );
        let text = status_text(&view, None);
        assert!(text.contains("running in the background"), "{text}");
        assert!(text.contains("No tablet connected."), "{text}");
        assert!(text.contains("Fix: Allow inkbridge-host"), "{text}");
        assert!(text.contains("--install-service"), "{text}");
    }

    /// Each connected tablet's line says what it shows and whether its
    /// keyboard types here.
    #[test]
    fn the_status_text_says_what_each_tablet_shows() {
        let tablet = |name: &str, display: Option<&str>, keyboard| crate::TabletStatus {
            name: name.into(),
            fingerprint: ib_transport::Fingerprint([1; 32]),
            usb: true,
            tcp: false,
            display: display.map(Into::into),
            keyboard,
        };
        let status = HostStatus {
            tablets: vec![
                tablet("Pad", None, true),
                tablet("iPad", Some("Extra screen"), false),
            ],
            ..HostStatus::default()
        };
        let view = control::status_view(
            &status,
            Runner::Cli,
            "pc",
            47_000,
            std::path::Path::new("/c"),
            2,
        );
        let text = status_text(&view, None);
        assert!(
            text.contains(
                "Connected: Pad over USB (QUIC), showing the main display; its keyboard types here."
            ),
            "{text}"
        );
        assert!(
            text.contains("showing Extra screen; its keyboard doesn't reach this computer."),
            "{text}"
        );
    }

    /// Each problem is printed once, when it appears, with its fix.
    #[test]
    fn new_problems_are_printed_once_with_their_fix() {
        let none = HostStatus::default();
        let one = HostStatus {
            problems: vec![HostProblem::accessibility(Runner::Cli)],
            ..HostStatus::default()
        };
        let lines = new_problems(&none, &one);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("Problem: The pen can't move the pointer"));
        assert!(lines[0].contains("\n  Fix: Allow the app that runs inkbridge-host"));
        assert_eq!(new_problems(&one, &one), Vec::<String>::new());
        assert_eq!(new_problems(&one, &none), Vec::<String>::new());
    }
}

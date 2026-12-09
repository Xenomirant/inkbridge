//! `inkbridge-host`: the host on the command line (the tray app runs the
//! same [`ib_host::service::Service`]).
//!
//! Usage: `inkbridge-host [--port N] [--pair] [--display N] [--extend] [--several-tablets] [--fake-sink]`,
//! `--list-paired`, `--forget N|all`, `--adb` (USB through adb reverse)
//! - `--pair`: open pairing even if tablets are already paired;
//! - `--display N`: show and draw on display N of `--list-displays`;
//! - `--extend`: macOS: the tablet is an extra screen, not a copy of one;
//!   with `--sharp` it is shaped so the tablet shows it pixel for pixel;
//! - `--several-tablets`: up to two tablets in session at once, each with its
//!   own picture, one pen drawing at a time (`--max-tablets N` for another
//!   limit); otherwise a tablet takes the computer over from the other;
//! - `--fake-sink`: log pen events instead of injecting them (testing).

use ib_host::service::{Service, ServiceOptions};
use ib_host::{HostStatus, platform};
use ib_session::PairingStore;
use ib_transport::PairingOffer;
use tracing_subscriber::EnvFilter;

/// `Host` falls back to a free port if this one is taken.
const DEFAULT_PORT: u16 = ib_protocol::DEFAULT_PORT;

struct Args {
    port: u16,
    force_pairing: bool,
    fake_sink: bool,
    /// Display to show, numbered from 1 as `--list-displays` prints them.
    display: Option<usize>,
    /// Advanced: keep `adb reverse` set up so a tablet on a USB cable
    /// connects through it.
    adb: bool,
    /// Several tablets at once, up to this many.
    several_tablets: Option<usize>,
    /// Advanced: the encode device (`--list-encoders`); `None`: automatic.
    encoder: Option<String>,
}

fn parse_args() -> anyhow::Result<Args> {
    parse(std::env::args().skip(1))
}

/// The arguments in `it`; the ones that are a command of their own run it
/// and exit.
fn parse(mut it: impl Iterator<Item = String>) -> anyhow::Result<Args> {
    let mut args = Args {
        port: DEFAULT_PORT,
        force_pairing: false,
        fake_sink: false,
        display: None,
        adb: false,
        several_tablets: None,
        encoder: None,
    };
    while let Some(a) = it.next() {
        match a.as_str() {
            "--port" => {
                args.port = it
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--port needs a value"))?
                    .parse()?;
            }
            "--pair" => args.force_pairing = true,
            "--several-tablets" => {
                args.several_tablets = Some(
                    args.several_tablets
                        .unwrap_or(ib_host::service::DEFAULT_MAX_TABLETS),
                );
            }
            "--max-tablets" => {
                let n: usize = it
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--max-tablets needs a number"))?
                    .parse()?;
                anyhow::ensure!(n >= 1, "--max-tablets needs at least 1");
                args.several_tablets = Some(n);
            }
            "--adb" => args.adb = true,
            "--display" => {
                args.display = Some(
                    it.next()
                        .ok_or_else(|| anyhow::anyhow!("--display needs a number"))?
                        .parse()?,
                );
            }
            "--extend" => {
                anyhow::ensure!(
                    platform::extend_supported(),
                    "the tablet as an extra screen needs macOS, or on Windows the virtual display driver (`--install-virtual-display`)"
                );
                platform::set_extend_by_default(true);
            }
            "--sharp" => platform::set_sharp_by_default(true),
            "--list-encoders" => print_and_exit(&ib_host::video::describe_encoders()),
            "--encoder" => {
                let id = it.next().ok_or_else(|| {
                    anyhow::anyhow!("--encoder needs an id from --list-encoders, or auto")
                })?;
                args.encoder = Some(id).filter(|id| id != "auto");
            }
            "--list-displays" => print_and_exit(&format!("{}\n", platform::describe_displays())),
            "--list-paired" => std::process::exit(run_list_paired()),
            "--forget" => {
                let which = it.next().ok_or_else(|| {
                    anyhow::anyhow!("--forget needs a number from --list-paired, or all")
                })?;
                std::process::exit(run_forget(&which));
            }
            "--fake-sink" => args.fake_sink = true,
            #[cfg(windows)]
            "--install-virtual-display" => std::process::exit(report(
                ib_host::vdd_setup::check_platform().and_then(|()| ib_host::vdd_setup::install()),
            )),
            #[cfg(windows)]
            "--detach-virtual-display" => std::process::exit(report(
                ib_capture::detach_virtual_monitor().map_err(Into::into),
            )),
            #[cfg(windows)]
            "--remove-virtual-display" => std::process::exit(report(ib_host::vdd_setup::remove())),
            "--fix-usb-routing" => std::process::exit(run_routing(true)),
            "--undo-usb-routing" => std::process::exit(run_routing(false)),
            #[cfg(all(target_os = "linux", feature = "wayland", feature = "vaapi"))]
            "--self-test" => {
                let report = it
                    .next()
                    .map_or_else(|| "inkbridge-selftest.txt".into(), std::path::PathBuf::from);
                // Own thread: the portal blocks while the desktop's dialog is open.
                let code = std::thread::spawn(move || ib_host::selftest::run(&report))
                    .join()
                    .map_err(|_| anyhow::anyhow!("self-test panicked"))??;
                std::process::exit(code);
            }
            "--setup-uinput" => std::process::exit(run_uinput(true)),
            "--remove-uinput-setup" => std::process::exit(run_uinput(false)),
            "-h" | "--help" => {
                print_help();
                std::process::exit(0);
            }
            other => anyhow::bail!("unknown argument: {other}"),
        }
    }
    Ok(args)
}

/// Prints `text` (a listing) and exits.
fn print_and_exit(text: &str) -> ! {
    print!("{text}");
    std::process::exit(0)
}

fn print_help() {
    println!(
        "inkbridge-host [--port N] [--pair] [--display N] [--extend] [--several-tablets] [--fake-sink]\n\
         inkbridge-host --extend [--sharp]   macOS: use the tablet as an extra screen (also in its Screen menu);\n\
         \x20                                  --sharp: pixel for pixel on the tablet, with thin bars\n\
         inkbridge-host --several-tablets    up to two tablets at once, each with its own picture, one pen drawing at a time\n\
         inkbridge-host --max-tablets N      up to N tablets at once (implies --several-tablets)\n\
         inkbridge-host --list-displays      number the connected displays for --display\n\
         inkbridge-host --list-encoders      list the video encoders (GPUs and the CPU) for --encoder\n\
         inkbridge-host --encoder ID|auto    Advanced: encode on this one (default auto: hardware, the capture GPU's first)\n\
         inkbridge-host --adb                USB without tethering (macOS, or tethering off): needs adb and USB debugging\n\
         inkbridge-host --list-paired        list the paired tablets (forgotten after 90 days unused)\n\
         inkbridge-host --forget N|all       unpair tablet N of --list-paired, or every tablet\n\
         inkbridge-host --install-virtual-display  Windows: let the tablet be an extra screen (third-party driver, asks for admin once)\n\
         inkbridge-host --remove-virtual-display   Windows: undo --install-virtual-display\n\
         inkbridge-host --detach-virtual-display   Windows: take the virtual monitor off the desktop (if it was left on)\n\
         inkbridge-host --fix-usb-routing    keep internet traffic off USB-tethered tablets (asks for admin once)\n\
         inkbridge-host --undo-usb-routing   restore Windows' automatic routing for them\n\
         inkbridge-host --setup-uinput       Linux: allow pen pressure via a virtual tablet (asks for admin once)\n\
         inkbridge-host --remove-uinput-setup  Linux: undo --setup-uinput\n\
         inkbridge-host --self-test [REPORT]  Linux: check encoder, screen sharing and pointer; write a report"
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

fn paired_store() -> anyhow::Result<PairingStore> {
    Ok(PairingStore::load(
        &ib_host::storage::config_dir().join("paired-devices.txt"),
    )?)
}

/// `--list-paired`: the paired tablets, numbered for `--forget`.
fn run_list_paired() -> i32 {
    let store = match paired_store() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e:#}");
            return 1;
        }
    };
    if store.devices().is_empty() {
        println!("No paired tablets.");
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    for (i, d) in store.devices().iter().enumerate() {
        let days = now.saturating_sub(d.last_used) / (24 * 60 * 60);
        let when = match days {
            0 => "today".to_owned(),
            1 => "yesterday".to_owned(),
            n => format!("{n} days ago"),
        };
        println!("{}: {} (last used {when})", i + 1, d.name);
    }
    0
}

/// `--forget N|all`: unpairs tablets; they need the QR code again.
fn run_forget(which: &str) -> i32 {
    let result = paired_store().and_then(|mut store| {
        if which == "all" {
            store.clear()?;
            println!("Forgot every paired tablet.");
            return Ok(());
        }
        let device = which
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1))
            .and_then(|i| store.devices().get(i).cloned())
            .ok_or_else(|| anyhow::anyhow!("no paired tablet {which}; see --list-paired"))?;
        store.remove(device.fingerprint)?;
        println!(
            "Forgot {}. It needs the QR code to connect again.",
            device.name
        );
        Ok(())
    });
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e:#}");
            1
        }
    }
}

fn run_uinput(enable: bool) -> i32 {
    match ib_host::platform::set_uinput_access(enable) {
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
    match ib_host::platform::set_usb_routing(fix) {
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

fn show_offer(offer: &PairingOffer, dir: &std::path::Path, host_name: &str) {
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
        ib_host::server::PAIRING_VALID.as_secs() / 60
    );
    // A real image scans far more reliably than terminal characters.
    match ib_host::pairing_page::write(dir, offer, host_name) {
        Ok(page) => {
            if let Err(e) = ib_host::pairing_page::open(&page) {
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

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
    let args = parse_args()?;
    let service = Service::start(&ServiceOptions {
        port: args.port,
        display: args.display,
        adb: args.adb,
        fake_sink: args.fake_sink,
        config_dir: None,
        runner: ib_host::Runner::Cli,
        several_tablets: args.several_tablets.is_some(),
        max_tablets: args
            .several_tablets
            .unwrap_or(ib_host::service::DEFAULT_MAX_TABLETS),
        encoder: args.encoder,
    })?;
    if args.force_pairing || service.host().paired_count().await == 0 {
        show_offer(
            &service.open_pairing().await?,
            service.config_dir(),
            service.name(),
        );
    } else {
        println!("Tablets already paired; run with --pair to pair another one.");
    }
    // Tell the user when a tablet pairs, and what keeps the host from
    // working fully.
    let mut status = service.status();
    let mut last = HostStatus::default();
    loop {
        let now = status.borrow_and_update().clone();
        if last.pairing_open && !now.pairing_open && now.tablet().is_some() {
            println!("Paired. Pairing is now closed.");
        }
        print_problems(&last, &now);
        last = now;
        tokio::select! {
            changed = status.changed() => {
                if changed.is_err() {
                    break;
                }
            }
            _ = tokio::signal::ctrl_c() => {
                println!("Shutting down.");
                break;
            }
        }
    }
    service.shutdown();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ib_host::{HostProblem, Runner};

    /// "Several tablets at once" is off unless asked for; on, it allows two
    /// tablets, or the number given.
    #[test]
    fn several_tablets_are_asked_for_on_the_command_line() {
        let parsed = |a: &[&str]| parse(a.iter().map(|s| (*s).to_owned()));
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
        let parsed = |a: &[&str]| parse(a.iter().map(|s| (*s).to_owned()));
        assert_eq!(parsed(&[]).unwrap().encoder, None);
        assert_eq!(
            parsed(&["--encoder", "pci-8086-a7a0"])
                .unwrap()
                .encoder
                .as_deref(),
            Some("pci-8086-a7a0")
        );
        assert_eq!(parsed(&["--encoder", "auto"]).unwrap().encoder, None);
        assert!(parsed(&["--encoder"]).is_err());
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

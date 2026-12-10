//! Small OS integrations for the host process.

use ib_geometry::Region;

/// Makes desktop coordinates physical pixels on every monitor. Must run
/// before any window or input API is used.
pub fn init_process() {
    #[cfg(windows)]
    {
        use windows::Win32::UI::HiDpi::{
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
        };
        // SAFETY: plain FFI call; failure (already set) is harmless.
        if let Err(e) =
            unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }
        {
            tracing::debug!("DPI awareness already set: {e}");
        }
    }
}

/// Advanced option (one admin approval): with USB tethering, Windows gives
/// the tablet's network the same priority as Ethernet/Wi-Fi and starts
/// sending part of the PC's internet traffic through the tablet. `fix`
/// raises the interface metric of tethering adapters so internet traffic
/// stays on the normal network (the direct link to the tablet keeps
/// working); `!fix` restores automatic metrics. Persists per adapter.
pub fn set_usb_routing(fix: bool) -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        let filter = "Get-NetAdapter | Where-Object { $_.InterfaceDescription -match 'Remote NDIS|RNDIS|NCM' }";
        let action = if fix {
            "Set-NetIPInterface -InterfaceMetric 500 -AddressFamily IPv4"
        } else {
            "Set-NetIPInterface -AutomaticMetric Enabled -AddressFamily IPv4"
        };
        let script = format!("{filter} | ForEach-Object {{ $_ | {action} }}");
        // Elevated child PowerShell: Windows shows its admin prompt.
        let status = crate::process::command("powershell.exe")
            .args(["-NoProfile", "-Command"])
            .arg(format!(
                "Start-Process powershell.exe -Verb RunAs -Wait -WindowStyle Hidden -ArgumentList '-NoProfile','-Command','{}'",
                script.replace('\'', "''")
            ))
            .status()?;
        anyhow::ensure!(
            status.success(),
            "the admin prompt was declined or PowerShell failed"
        );
        if crate::usb::tether_links().is_empty() {
            println!(
                "Note: no tablet is tethered right now; plug it in with USB tethering on and run this again."
            );
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = fix;
        anyhow::bail!("only needed on Windows")
    }
}

/// The udev rule behind `--setup-uinput`: gives the logged-in desktop user
/// (systemd-logind's `uaccess`, as for webcams) access to `/dev/uinput`.
pub const UINPUT_RULE_PATH: &str = "/etc/udev/rules.d/60-inkbridge-uinput.rules";
pub const UINPUT_RULE: &str = "# Inkbridge: let the logged-in user create a virtual pen (uinput).\n\
KERNEL==\"uinput\", SUBSYSTEM==\"misc\", TAG+=\"uaccess\", OPTIONS+=\"static_node=uinput\"\n";
pub const UINPUT_MODULE_PATH: &str = "/etc/modules-load.d/inkbridge-uinput.conf";

/// Advanced option (Linux, one admin prompt): installs or removes the uinput
/// access rule. Uses `pkexec` (the desktop's own admin prompt) when present.
pub fn set_uinput_access(enable: bool) -> anyhow::Result<()> {
    let script = if enable {
        format!(
            "printf '%s' '{UINPUT_RULE}' > {UINPUT_RULE_PATH} && echo uinput > {UINPUT_MODULE_PATH} && \
             modprobe uinput && udevadm control --reload-rules && udevadm trigger --name-match=uinput"
        )
    } else {
        // The access given to the logged-in user stays on the device node
        // until a reboot unless it is cleared here.
        format!(
            "rm -f {UINPUT_RULE_PATH} {UINPUT_MODULE_PATH} && udevadm control --reload-rules && \
             {{ ! command -v setfacl >/dev/null || setfacl -b /dev/uinput; }}"
        )
    };
    let has_pkexec = crate::process::command("pkexec")
        .arg("--version")
        .output()
        .is_ok();
    if !has_pkexec {
        anyhow::bail!(
            "no graphical admin prompt (pkexec) found. Run instead:\n  sudo sh -c \"{script}\""
        );
    }
    let status = crate::process::command("pkexec")
        .args(["sh", "-c", &script])
        .status()?;
    anyhow::ensure!(
        status.success(),
        "the admin prompt was declined or the commands failed"
    );
    Ok(())
}

/// Gives the pen thread priority over normal work so injection isn't
/// delayed by background load.
pub fn raise_thread_priority() {
    #[cfg(windows)]
    {
        use windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
        };
        // SAFETY: GetCurrentThread returns a pseudo-handle valid for this call.
        if let Err(e) = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) } {
            tracing::warn!("could not raise pen thread priority: {e}");
        }
    }
    #[cfg(target_os = "macos")]
    {
        // SAFETY: plain FFI call that only changes the calling thread's QoS class.
        let rc = unsafe {
            libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0)
        };
        if rc != 0 {
            tracing::warn!("could not raise pen thread priority: error {rc}");
        }
    }
}

/// The screen capture backend for a new tablet session showing `display`
/// (`None`: the main one): on Wayland the extra screen's own stream, or the
/// portal stream granted at startup, which every session on the main
/// display shares; otherwise the OS default.
pub fn capture_source(
    display: Option<u64>,
) -> Result<Box<dyn ib_capture::ScreenSource>, ib_capture::CaptureError> {
    #[cfg(all(target_os = "linux", feature = "wayland"))]
    {
        if let Some(extra) = display.and_then(|id| Displays::get().extra_capture(id)) {
            return Ok(extra);
        }
        if let Some(d) = crate::wayland::desktop() {
            return Ok(d.capture());
        }
    }
    // The other OSes' capture is made for a display by `mac_source` and
    // `windows_source`.
    #[cfg(not(all(target_os = "linux", feature = "wayland")))]
    let _ = display;
    ib_capture::platform_source()
}

/// Whether this Mac can capture the display chosen in the system picker
/// (ADR-0020), so "capture without asking" is a choice.
pub fn screen_picker_available() -> bool {
    #[cfg(target_os = "macos")]
    {
        ib_capture::picker_supported()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// Whether sessions can stream the screen. On macOS this doesn't touch the
/// capture backend, so the Screen Recording prompt appears when a tablet
/// first connects rather than when the host starts.
pub fn video_supported() -> bool {
    #[cfg(target_os = "macos")]
    {
        true
    }
    #[cfg(not(target_os = "macos"))]
    {
        capture_source(None).is_ok()
    }
}

/// Tells the user, before macOS does, which permissions it will ask for
/// and why. Prints nothing once they are granted.
pub fn explain_permissions() {
    #[cfg(target_os = "macos")]
    {
        let pen = !ib_inject::pen_access_granted();
        let screen = !ib_capture::screen_access_granted();
        if pen || screen {
            println!("macOS will ask you to allow the following for the app that runs this host:");
        }
        if screen {
            println!(
                "  - Screen Recording, when your tablet connects: to show this screen on the \
                 tablet. No audio is captured and nothing is stored."
            );
        }
        if pen {
            println!(
                "  - Accessibility, when you first use the pen: to move the pointer and draw."
            );
        }
        if pen || screen {
            println!("Inkbridge sends the picture only to your paired tablet.\n");
        }
    }
}

/// The pen backend, on display `display` (`None`: the main one) until a
/// tablet's session puts it elsewhere. Linux: the uinput virtual tablet
/// (pressure; Advanced option), else on Wayland the portal pointer (no
/// setup, no pressure).
pub fn pen_sink(
    desktop: Region,
    display: Option<u64>,
) -> Result<Box<dyn ib_inject::PenSink>, ib_inject::InjectError> {
    // A display that was unplugged: the pen covers the main display.
    #[cfg(target_os = "macos")]
    if let Some(id) = still_connected(display).and_then(|id| u32::try_from(id).ok()) {
        return Ok(Box::new(ib_inject::MacPenSink::on_display(id)));
    }
    #[cfg(windows)]
    if let Some(display) = still_connected(display)
        .and_then(|id| Displays::get().all().into_iter().find(|d| d.id == id))
    {
        let mut sink = ib_inject::platform_sink(desktop)?;
        sink.set_display(display.id, display.bounds);
        return Ok(sink);
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = display;
    let sink = ib_inject::platform_sink(desktop);
    #[cfg(all(target_os = "linux", feature = "wayland"))]
    {
        let sink = match sink {
            Ok(s) => Ok(s),
            Err(e) => match crate::wayland::desktop()
                .and_then(crate::wayland::WaylandDesktop::pointer_sink)
            {
                Some(s) => {
                    tracing::info!(
                        "pen works as a mouse (no pressure); run --setup-uinput for pressure"
                    );
                    Ok(s)
                }
                None => Err(e),
            },
        };
        // Pen, touch and keys follow the display shown (the extra screen).
        sink.map(|s| {
            use crate::linux_sink::{DisplaySink, GnomeMapper, Uinput};
            let uinput = (s.name() == "linux-uinput").then(|| Uinput {
                make_extra: Box::new(move |place| {
                    ib_inject::UinputPenSink::for_extra_screen(desktop, place)
                        .map(|d| Box::new(d) as Box<dyn ib_inject::PenSink>)
                }),
                mapper: Box::new(GnomeMapper::default()),
            });
            Box::new(DisplaySink::new(s, uinput)) as Box<dyn ib_inject::PenSink>
        })
    }
    #[cfg(not(all(target_os = "linux", feature = "wayland")))]
    sink
}

// The displays and the extra screen: `crate::displays` (the logic and the
// per-OS backends). These are its entry points for the host outside a
// session; a session uses `Displays` itself, as its tablet.

use crate::displays::Displays;
pub use crate::displays::{EXTRA_NAME, ExtraScreen};

/// The displays the host could show, main display first.
pub fn displays() -> Vec<ib_capture::Display> {
    Displays::get().all()
}

/// The main display, unless the OS lists none.
pub fn main_display() -> Option<ib_capture::Display> {
    Displays::get().all().into_iter().next()
}

/// Whether this computer can make the tablet an extra display.
pub fn extend_supported() -> bool {
    Displays::get().extend_supported()
}

/// `--extend`: tablets start as an extra display, whatever they showed last.
pub fn set_extend_by_default(wanted: bool) {
    Displays::get().set_default_extend(wanted);
}

/// Whether the command line asked for the tablet as an extra display.
pub fn extend_by_default() -> bool {
    Displays::get().extend_by_default()
}

/// `--sharp`: the extra display is the pixel-for-pixel kind.
pub fn set_sharp_by_default(wanted: bool) {
    Displays::get().set_default_sharp(wanted);
}

/// Keeps what each tablet shows in `path` (the config folder), so it starts
/// there again after a restart.
pub fn remember_displays_in(path: &std::path::Path) -> std::io::Result<()> {
    Displays::get().remember_in(path)
}

/// Removes the extra display and stops writing down what tablets show (the
/// host stops). Windows on it move to the other displays.
pub fn stop_displays() {
    let displays = Displays::get();
    displays.stop_all();
    displays.stop_remembering();
}

/// One line per display for `--list-displays`, numbered as `--display` counts.
pub fn describe_displays() -> String {
    Displays::get().describe()
}

/// `--display N`: tablets show display `number` (1-based, as listed) and
/// draw on it. Returns it.
pub fn select_display(number: usize) -> anyhow::Result<ib_capture::Display> {
    let Some(index) = number.checked_sub(1) else {
        anyhow::bail!("displays are numbered from 1:\n{}", describe_displays());
    };
    Displays::get().set_default_display(index)
}

/// Display `id`, unless it is gone (unplugged since it was chosen): then
/// capture and the pen use the main display.
#[cfg(any(target_os = "macos", windows))]
fn still_connected(id: Option<u64>) -> Option<u64> {
    id.filter(|&id| Displays::get().connected(id))
}

/// macOS screen capture on display `display` (`None`: the main one).
#[cfg(target_os = "macos")]
pub fn mac_source(
    gpu: bool,
    display: Option<u64>,
) -> Result<ib_capture::MacScreenSource, ib_capture::CaptureError> {
    let source = if gpu {
        ib_capture::MacScreenSource::new_gpu()?
    } else {
        ib_capture::MacScreenSource::new()?
    };
    match still_connected(display) {
        Some(id) => source.on_display(id),
        None => Ok(source),
    }
}

/// Windows screen capture on display `display` (`None`: the main one): GPU
/// frames for the hardware encoder, CPU frames for the software one.
#[cfg(windows)]
pub fn windows_source(gpu: bool, display: Option<u64>) -> ib_capture::WindowsScreenSource {
    let source = if gpu {
        // On the chosen GPU, if one is (ADR-0015): its encoder then takes
        // the frames without a copy between GPUs.
        let chosen = crate::video::chosen_encoder()
            .filter(|id| ib_capture::gpu_adapters().iter().any(|a| a.id == *id));
        ib_capture::WindowsScreenSource::new_gpu().on_adapter(chosen)
    } else {
        ib_capture::WindowsScreenSource::new()
    };
    match still_connected(display) {
        Some(id) => source.on_display(id),
        None => source,
    }
}

/// Bounds of the primary display in physical pixels.
pub fn primary_display() -> Region {
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};
        // SAFETY: plain FFI calls without pointers.
        let (w, h) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
        if let (Ok(width), Ok(height)) = (u32::try_from(w), u32::try_from(h))
            && width > 0
            && height > 0
        {
            return Region {
                x: 0,
                y: 0,
                width,
                height,
            };
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(d) = capture_source(None).and_then(|s| s.displays())
            && let Some(primary) = d.into_iter().find(|d| d.primary)
        {
            return primary.bounds;
        }
    }
    #[cfg(target_os = "macos")]
    {
        let (region, _) = ib_inject::main_display();
        if region.width > 0 && region.height > 0 {
            return region;
        }
    }
    Region {
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
    }
}

/// What this computer calls its modifier keys: Command/Windows, Control,
/// Option/Alt, Shift. Shown on the tablet's key row.
pub fn key_names() -> [&'static str; 4] {
    if cfg!(target_os = "macos") {
        ["⌘", "⌃", "⌥", "⇧"]
    } else if cfg!(windows) {
        ["Win", "Ctrl", "Alt", "Shift"]
    } else {
        ["Super", "Ctrl", "Alt", "Shift"]
    }
}

/// The computer's name as shown on the tablet.
pub fn host_name() -> String {
    #[cfg(target_os = "macos")]
    if let Ok(out) = crate::process::command("scutil")
        .args(["--get", "ComputerName"])
        .output()
        && let Ok(name) = String::from_utf8(out.stdout)
        && !name.trim().is_empty()
    {
        return name.trim().to_owned();
    }
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "Inkbridge host".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_display_number_that_is_not_listed_is_refused() {
        assert!(select_display(0).is_err());
        let e = select_display(99).unwrap_err().to_string();
        assert!(e.contains("there is no display 99"), "{e}");
    }

    #[test]
    fn displays_are_numbered_from_one_with_the_main_one_first() {
        let all = displays();
        if let Some(first) = all.first() {
            assert!(first.primary);
            assert!(describe_displays().starts_with("1: "));
        }
    }
}

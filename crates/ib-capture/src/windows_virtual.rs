//! The tablet as an extra screen on Windows, through the Virtual Display
//! Driver (`MttVDD`, MIT licence, <https://github.com/VirtualDrivers/Virtual-Display-Driver>).
//!
//! Windows has no API for a virtual monitor; it takes an Indirect Display
//! driver. Installing it is an Advanced option of the host (one admin
//! prompt, `--install-virtual-display`). Everything here runs without
//! admin rights:
//!
//! - The driver reads its modes and monitor count from `vdd_settings.xml`
//!   in the folder that
//!   `HKLM\SOFTWARE\MikeTheTech\VirtualDisplayDriver\VDDPATH` names. The
//!   installer points it at a folder the user may write, so the host adds
//!   the tablet's shape there when it is missing.
//! - The driver has [`MONITORS`] monitors, one per tablet that is an extra
//!   screen at the same time (it treats a count of 0 as invalid). The host
//!   **attaches** one that no other extra screen holds to the desktop with
//!   the tablet's mode while the tablet is an extra screen and **detaches**
//!   it otherwise, with the normal display settings API, as the Settings
//!   app does. No driver restart is involved. Windows may put a monitor on
//!   the desktop by itself (one new to it, after the driver starts), so
//!   the host keeps track of which monitors its extra screens hold, and
//!   takes the others off the desktop before it places one.
//! - The driver rereads its settings on `RELOAD_DRIVER` on its control pipe
//!   (`\\.\pipe\MTTVirtualDisplayPipe`, UTF-16 commands). This driver
//!   version's process restarts then (Windows logs a user-mode driver crash
//!   and starts it again), and all its monitors go and come back. So the
//!   host reloads it only when no other tablet's extra screen is on it: for
//!   a new tablet shape (the installer writes the common ones up front),
//!   and once for an install by an older version, which has one monitor.
//!
//! Note: the driver's pipe accepts commands from any local program.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use ib_protocol::Region;
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE};
use windows::Win32::Graphics::Gdi::{
    CDS_NORESET, CDS_TYPE, CDS_UPDATEREGISTRY, ChangeDisplaySettingsExW, DEVMODEW,
    DISP_CHANGE_SUCCESSFUL, DISPLAY_DEVICE_ATTACHED_TO_DESKTOP, DISPLAY_DEVICE_PRIMARY_DEVICE,
    DISPLAY_DEVICEW, DM_PELSHEIGHT, DM_PELSWIDTH, DM_POSITION, ENUM_CURRENT_SETTINGS,
    EnumDisplayDevicesW, EnumDisplaySettingsW,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_NONE, OPEN_EXISTING, ReadFile, WriteFile,
};
use windows::Win32::System::Pipes::{PIPE_READMODE_MESSAGE, SetNamedPipeHandleState};
use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows::core::{HSTRING, PCWSTR, w};

use crate::CaptureError;
use crate::vdd_settings::{
    self, MONITORS, Monitor, choose_monitor, display_number, place, settings_count, strays,
};

/// The driver's control pipe.
const PIPE: &str = r"\\.\pipe\MTTVirtualDisplayPipe";
/// The adapter name the driver's INF gives its device.
const ADAPTER_NAME: &str = "Virtual Display Driver";

/// What this process knows of the driver.
#[derive(Debug)]
struct Driver {
    /// Device names of the monitors that live extra screens
    /// ([`WindowsVirtualDisplay`]) hold. Being on the desktop doesn't say
    /// it: Windows may put a monitor there by itself.
    owned: BTreeSet<String>,
    /// The count the host last tried to reload the driver with in this
    /// run, if it did. Once sent, also kept in [`RELOAD_NOTE`] for later
    /// runs.
    reloaded_for: Option<u32>,
}

impl Driver {
    /// `listed` as [`Monitor`]s: held ones are those another extra screen
    /// than the caller's (`own`) holds.
    fn monitors(&self, listed: &[Listed], own: Option<&str>) -> Vec<Monitor> {
        listed
            .iter()
            .filter_map(|m| {
                Some(Monitor {
                    number: display_number(&m.device)?,
                    attached: m.attached,
                    owned: self.owned.contains(&m.device) && Some(m.device.as_str()) != own,
                })
            })
            .collect()
    }
}

/// Locked while this process changes the driver or its monitors: choosing
/// a monitor and attaching it, detaching one, reloading the driver. Two
/// tablets' extra screens may be made, reshaped and dropped at once.
static DRIVER: Mutex<Driver> = Mutex::new(Driver {
    owned: BTreeSet::new(),
    reloaded_for: None,
});

/// The host's note of the count it last reloaded the driver with, next to
/// the settings: monitors the settings have but Windows doesn't list ask
/// for one reload per count, not one per host run.
const RELOAD_NOTE: &str = "inkbridge_reloaded_for.txt";

fn driver_lock() -> MutexGuard<'static, Driver> {
    DRIVER.lock().unwrap_or_else(PoisonError::into_inner)
}

/// After the driver starts, how long no monitor must come onto the
/// desktop by itself before the host places one, and the longest it
/// waits for that.
const SETTLE: Duration = Duration::from_secs(2);
const SETTLE_AT_MOST: Duration = Duration::from_secs(10);

fn failed(e: impl std::fmt::Display) -> CaptureError {
    CaptureError::Failed(e.to_string())
}

/// Sends one command to the driver; returns its reply, if any. The driver
/// serves one client at a time and has no pipe for a moment while its
/// adapter restarts (after each count change), so this retries briefly.
fn command(cmd: &str) -> Result<String, CaptureError> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match command_once(cmd) {
            Ok(reply) => return Ok(reply),
            Err(e) if Instant::now() > deadline => return Err(e),
            Err(_) => std::thread::sleep(Duration::from_millis(200)),
        }
    }
}

fn command_once(cmd: &str) -> Result<String, CaptureError> {
    let name = HSTRING::from(PIPE);
    // SAFETY: valid NUL-terminated path; the handle is closed below.
    let pipe = unsafe {
        CreateFileW(
            &name,
            (GENERIC_READ | GENERIC_WRITE).0,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
    }
    .map_err(|e| {
        CaptureError::Unavailable(format!(
            "the virtual display driver isn't running ({e}); install it with \
             `inkbridge-host --install-virtual-display`"
        ))
    })?;
    let result = exchange(pipe, cmd);
    // SAFETY: `pipe` was opened above and is closed once.
    let _ = unsafe { CloseHandle(pipe) };
    result
}

fn exchange(pipe: HANDLE, cmd: &str) -> Result<String, CaptureError> {
    let mode = PIPE_READMODE_MESSAGE;
    // SAFETY: valid pipe handle and a pointer to a local value.
    unsafe { SetNamedPipeHandleState(pipe, Some(&raw const mode), None, None) }.map_err(failed)?;
    let bytes: Vec<u8> = cmd.encode_utf16().flat_map(u16::to_le_bytes).collect();
    // SAFETY: valid handle and buffer.
    unsafe { WriteFile(pipe, Some(&bytes), None, None) }.map_err(failed)?;
    if !cmd.starts_with("PING") {
        // The other commands log to the pipe while the driver restarts;
        // nothing in it is needed.
        return Ok(String::new());
    }
    let mut reply = [0u8; 512];
    let mut read = 0u32;
    // SAFETY: valid handle, buffer and count.
    unsafe { ReadFile(pipe, Some(&mut reply), Some(&raw mut read), None) }.map_err(failed)?;
    Ok(String::from_utf8_lossy(&reply[..read as usize]).into_owned())
}

/// The folder holding the driver's settings, from the installer's
/// registry value.
fn settings_dir() -> Option<PathBuf> {
    let mut buf = [0u16; 512];
    let mut size = u32::try_from(std::mem::size_of_val(&buf)).ok()?;
    // SAFETY: valid key/value names, buffer and size.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!(r"SOFTWARE\MikeTheTech\VirtualDisplayDriver"),
            w!("VDDPATH"),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&raw mut size),
        )
    };
    if status.is_err() {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(PathBuf::from(String::from_utf16_lossy(&buf[..len])))
}

/// Makes sure the driver offers `mode` and has its monitors, reloading it
/// if that is needed and allowed. `own`: the monitor the caller holds now,
/// if any (a reshape). Returns whether the driver was reloaded: every
/// monitor is off the desktop then.
fn prepare(driver: &mut Driver, mode: (u32, u32), own: Option<&str>) -> Result<bool, CaptureError> {
    let dir = settings_dir().ok_or_else(|| {
        CaptureError::Unavailable("the virtual display driver isn't set up by Inkbridge".into())
    })?;
    let path = dir.join("vdd_settings.xml");
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let listed = find_monitors();
    let note = dir.join(RELOAD_NOTE);
    let reloaded_for = driver.reloaded_for.or_else(|| {
        vdd_settings::reloaded_for(&std::fs::read_to_string(&note).unwrap_or_default())
    });
    let needs = vdd_settings::needs(&text, mode, &render_gpu(), listed.len(), reloaded_for);
    if !needs.reload() {
        return Ok(false);
    }
    // A reload takes every monitor away for a moment, also another
    // tablet's extra screen: never under it.
    let busy = driver.monitors(&listed, own).iter().any(|m| m.owned);
    let written = if busy {
        Err("another tablet's extra screen is on the driver".to_owned())
    } else if let Some(xml) = &needs.settings {
        std::fs::write(&path, xml).map_err(|e| format!("can't write {}: {e}", path.display()))
    } else {
        Ok(())
    };
    if let Err(why) = written {
        if needs.new_mode {
            return Err(CaptureError::Unavailable(format!(
                "the virtual display driver can't take this tablet's shape now ({why}); \
                 it can once the other tablet's extra screen is closed"
            )));
        }
        // Only more monitors were wanted: go on with the ones there are.
        tracing::warn!(
            "virtual display driver: not reloading it {} ({why})",
            needs.reason()
        );
        return Ok(false);
    }
    tracing::info!(
        "virtual display driver: reloading it {}. Windows logs this once as a crash of a \
         user-mode driver (MttVDD) and starts the driver again",
        needs.reason()
    );
    let count = needs
        .settings
        .as_deref()
        .map_or_else(|| settings_count(&text), settings_count);
    // Tried once in this run, sent or not; noted for later runs once sent.
    driver.reloaded_for = Some(count);
    command("RELOAD_DRIVER")?;
    if let Err(e) = std::fs::write(&note, format!("{count}\n")) {
        tracing::warn!(
            "virtual display driver: can't write {}: {e}",
            note.display()
        );
    }
    // The old monitors may still be listed for a moment: wait for them to
    // go (at most briefly, a restart quicker than the polling is missed).
    let deadline = Instant::now() + Duration::from_secs(2);
    while find_monitors() == listed && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    // No other extra screen holds a monitor (not busy), and the caller's
    // own went with the reload.
    settle(driver, usize::try_from(count).unwrap_or(usize::MAX));
    Ok(true)
}

/// Waits for the driver's `count` monitors, then takes every monitor that
/// no extra screen holds off the desktop as Windows puts it there, until
/// none came for [`SETTLE`]. Windows may list a monitor before it arrives,
/// puts monitors new to it on the desktop, and brings back those it had
/// there. The log says when, so the wait can be measured.
fn settle(driver: &Driver, count: usize) {
    let start = Instant::now();
    wait_for_monitors(count);
    let mut quiet = Instant::now();
    while quiet.elapsed() < SETTLE && start.elapsed() < SETTLE_AT_MOST {
        let listed = find_monitors();
        for number in strays(&driver.monitors(&listed, None), None) {
            let Some(device) = device_of(&listed, number) else {
                continue;
            };
            match detach(device) {
                Ok(()) => {
                    tracing::info!(
                        "virtual display driver: took {device} off the desktop, {} ms after \
                         the driver started",
                        start.elapsed().as_millis()
                    );
                    quiet = Instant::now();
                }
                Err(e) => tracing::warn!("virtual display driver: {e}"),
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The graphics adapter that drives the main monitor, by name. The driver
/// renders on it, so capturing the virtual monitor stays on that GPU (on
/// a PC with two, "default" may pick one without a monitor).
pub fn render_gpu() -> String {
    for (device, flags) in display_devices() {
        if flags & DISPLAY_DEVICE_PRIMARY_DEVICE.0 != 0 {
            return wide(&device.DeviceString);
        }
    }
    "default".into()
}

fn wide(s: &[u16]) -> String {
    let len = s.iter().position(|&c| c == 0).unwrap_or(s.len());
    String::from_utf16_lossy(&s[..len])
}

/// Windows' display devices, each with its state flags.
fn display_devices() -> Vec<(DISPLAY_DEVICEW, u32)> {
    let mut all = Vec::new();
    for i in 0.. {
        let mut device = DISPLAY_DEVICEW {
            cb: u32::try_from(size_of::<DISPLAY_DEVICEW>()).unwrap_or(0),
            ..Default::default()
        };
        // SAFETY: `device` has its size set; index enumeration stops at false.
        if !unsafe { EnumDisplayDevicesW(PCWSTR::null(), i, &raw mut device, 0) }.as_bool() {
            break;
        }
        let flags = device.StateFlags.0;
        all.push((device, flags));
    }
    all
}

/// One of the driver's monitors as Windows lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Listed {
    /// Its device name (`\\.\DISPLAYn`).
    device: String,
    /// Part of the desktop.
    attached: bool,
}

/// The driver's monitors.
fn find_monitors() -> Vec<Listed> {
    display_devices()
        .into_iter()
        .filter(|(device, _)| wide(&device.DeviceString) == ADAPTER_NAME)
        .map(|(device, flags)| Listed {
            device: wide(&device.DeviceName),
            attached: flags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP.0 != 0,
        })
        .collect()
}

/// The device name of monitor `number` in `listed`.
fn device_of(listed: &[Listed], number: u32) -> Option<&str> {
    listed
        .iter()
        .map(|m| m.device.as_str())
        .find(|device| display_number(device) == Some(number))
}

/// Where monitor `device` (its NUL-terminated name) is on the desktop, if
/// it is on it.
fn current_region(device: &[u16]) -> Option<Region> {
    let mut mode = DEVMODEW {
        dmSize: u16::try_from(size_of::<DEVMODEW>()).unwrap_or(0),
        ..Default::default()
    };
    // SAFETY: `device` is a NUL-terminated device name and `mode` a
    // DEVMODEW with its size set.
    let found = unsafe {
        EnumDisplaySettingsW(
            PCWSTR(device.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &raw mut mode,
        )
    };
    if !found.as_bool() {
        return None;
    }
    // SAFETY: for a display (not a printer) Windows fills the position
    // half of this union; both halves are plain numbers.
    let at = unsafe { mode.Anonymous1.Anonymous2.dmPosition };
    Some(Region {
        x: at.x,
        y: at.y,
        width: mode.dmPelsWidth,
        height: mode.dmPelsHeight,
    })
}

/// The monitors on the desktop besides `except`: the computer's own, and
/// the driver's (other tablets' extra screens).
fn desktop(except: &str) -> (Vec<Region>, Vec<Region>) {
    let (mut real, mut virtual_) = (Vec::new(), Vec::new());
    for (device, flags) in display_devices() {
        if flags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP.0 == 0 || wide(&device.DeviceName) == except {
            continue;
        }
        let Some(region) = current_region(&device.DeviceName) else {
            continue;
        };
        if wide(&device.DeviceString) == ADAPTER_NAME {
            virtual_.push(region);
        } else {
            real.push(region);
        }
    }
    (real, virtual_)
}

/// Gives monitor `device` the size `w × h` and puts it at `at`.
fn set_mode(device: &str, (w, h): (u32, u32), at: (i32, i32)) -> Result<(), CaptureError> {
    let name = HSTRING::from(device);
    let mut mode = DEVMODEW {
        dmSize: u16::try_from(size_of::<DEVMODEW>()).unwrap_or(0),
        dmFields: DM_PELSWIDTH | DM_PELSHEIGHT | DM_POSITION,
        dmPelsWidth: w,
        dmPelsHeight: h,
        ..Default::default()
    };
    mode.Anonymous1.Anonymous2.dmPosition.x = at.0;
    mode.Anonymous1.Anonymous2.dmPosition.y = at.1;
    // SAFETY: valid device name and DEVMODEW; stage, then apply all.
    let staged = unsafe {
        ChangeDisplaySettingsExW(
            &name,
            Some(&raw const mode),
            None,
            CDS_UPDATEREGISTRY | CDS_NORESET,
            None,
        )
    };
    if staged != DISP_CHANGE_SUCCESSFUL {
        return Err(failed(format!(
            "Windows refused the mode {w}x{h} ({staged:?})"
        )));
    }
    // SAFETY: null device and mode apply the staged changes.
    let applied =
        unsafe { ChangeDisplaySettingsExW(PCWSTR::null(), None, None, CDS_TYPE::default(), None) };
    if applied != DISP_CHANGE_SUCCESSFUL {
        return Err(failed(format!(
            "Windows didn't apply the display change ({applied:?})"
        )));
    }
    Ok(())
}

/// Takes monitor `device` off the desktop (it stays known to Windows, so
/// it can come back without restarting the driver).
fn detach(device: &str) -> Result<(), CaptureError> {
    let name = HSTRING::from(device);
    let mode = DEVMODEW {
        dmSize: u16::try_from(size_of::<DEVMODEW>()).unwrap_or(0),
        dmFields: DM_PELSWIDTH | DM_PELSHEIGHT | DM_POSITION,
        ..Default::default()
    };
    // SAFETY: valid device name and DEVMODEW; stage, then apply all.
    let staged = unsafe {
        ChangeDisplaySettingsExW(
            &name,
            Some(&raw const mode),
            None,
            CDS_UPDATEREGISTRY | CDS_NORESET,
            None,
        )
    };
    if staged != DISP_CHANGE_SUCCESSFUL {
        return Err(failed(format!(
            "Windows refused to detach {device} ({staged:?})"
        )));
    }
    // SAFETY: null device and mode apply the staged changes.
    let applied =
        unsafe { ChangeDisplaySettingsExW(PCWSTR::null(), None, None, CDS_TYPE::default(), None) };
    if applied != DISP_CHANGE_SUCCESSFUL {
        return Err(failed(format!(
            "Windows didn't apply the display change ({applied:?})"
        )));
    }
    Ok(())
}

/// Takes the driver's monitors that no extra screen holds off the desktop.
/// For start-up (after a crash or restart) and by hand: a monitor belongs
/// on the desktop only while a tablet is an extra screen.
pub fn detach_virtual_monitor() -> Result<(), CaptureError> {
    let driver = driver_lock();
    let listed = find_monitors();
    for number in strays(&driver.monitors(&listed, None), None) {
        if let Some(device) = device_of(&listed, number) {
            detach(device)?;
        }
    }
    Ok(())
}

/// For the installer, once the driver is installed: waits for its
/// [`MONITORS`] monitors and takes them off the desktop, also those that
/// come a moment later.
pub fn settle_new_monitors() {
    settle(
        &driver_lock(),
        usize::try_from(MONITORS).unwrap_or(usize::MAX),
    );
}

/// One of the driver's monitors, shaped like the tablet, for as long as it
/// lives.
#[derive(Debug)]
pub struct WindowsVirtualDisplay {
    /// Its place (below [`MONITORS`]): where it goes on the desktop, and
    /// which monitor it prefers.
    index: usize,
    /// Its device name (`\\.\DISPLAYn`).
    device: String,
    id: u32,
    size: (u32, u32),
    picture: (u32, u32),
    sharp: bool,
}

impl WindowsVirtualDisplay {
    /// Whether the driver is installed and answering.
    pub fn supported() -> bool {
        // Its reply can be preceded by log messages, so reaching the pipe
        // is the test.
        settings_dir().is_some() && command_once("PING").is_ok()
    }

    /// Puts a free monitor of the driver on the desktop with `width ×
    /// height` pixels, for the extra screen at `index` (a place below
    /// [`MONITORS`]; two screens at once have different places).
    /// `picture` and `sharp` are kept for the caller (the mode is the same
    /// either way here).
    pub fn new(
        index: usize,
        width: u32,
        height: u32,
        picture: (u32, u32),
        sharp: bool,
    ) -> Result<Self, CaptureError> {
        let (device, id) = show(index, (width, height), None)?;
        Ok(Self {
            index,
            id,
            device,
            size: (width, height),
            picture,
            sharp,
        })
    }

    /// Gives the monitor another shape (the tablet turned).
    pub fn resize(
        &mut self,
        width: u32,
        height: u32,
        picture: (u32, u32),
    ) -> Result<(), CaptureError> {
        if self.size != (width, height) {
            let (device, id) = show(self.index, (width, height), Some(&self.device))?;
            self.id = id;
            self.device = device;
            self.size = (width, height);
        }
        self.picture = picture;
        Ok(())
    }

    pub fn sharp(&self) -> bool {
        self.sharp
    }

    /// The tablet drawing area this display was last shaped for.
    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// Windows' number for the monitor, as capture and the pen use it.
    pub fn id(&self) -> u32 {
        self.id
    }
}

fn number(device: &str) -> Result<u32, CaptureError> {
    display_number(device).ok_or_else(|| failed(format!("unexpected display name {device}")))
}

/// Attaches a monitor of the driver with `mode` for the extra screen at
/// `index` (adding the mode to the driver's settings first if it is new):
/// `own` if the caller holds one, else one no other extra screen holds.
/// Returns its device name and number, and from then on it is held. If it
/// fails after changing a monitor that wasn't the caller's, that monitor
/// is taken off the desktop again.
fn show(index: usize, mode: (u32, u32), own: Option<&str>) -> Result<(String, u32), CaptureError> {
    let mut driver = driver_lock();
    // Right after installing, starting or reloading, the monitors take a
    // moment.
    wait_for_monitors(1);
    let reloaded = prepare(&mut driver, mode, own)?;
    wait_for_monitors(1);
    let listed = find_monitors();
    let monitors = driver.monitors(&listed, own);
    let device = if let Some(own) =
        own.filter(|own| !reloaded && listed.iter().any(|m| m.device == **own))
    {
        own.to_owned()
    } else {
        free_monitor(&listed, &monitors, index)?
    };
    let id = number(&device)?;
    // Monitors Windows put on the desktop by itself would take the place.
    for number in strays(&monitors, Some(id)) {
        if let Some(stray) = device_of(&listed, number)
            && let Err(e) = detach(stray)
        {
            tracing::warn!("virtual display driver: {e}");
        }
    }
    let (real, virtual_) = desktop(&device);
    let shown = set_mode(&device, mode, place(index, &real, &virtual_, mode.0))
        .and_then(|()| wait_until_attached(&device));
    if let Err(e) = shown {
        // The caller's own stays held until it is dropped; any other one
        // must not stay on the desktop with nobody holding it.
        if Some(device.as_str()) != own
            && let Err(undo) = detach(&device)
        {
            tracing::warn!("virtual display driver: {undo}");
        }
        return Err(e);
    }
    if let Some(own) = own {
        driver.owned.remove(own);
    }
    driver.owned.insert(device.clone());
    Ok((device, id))
}

/// The device name of a monitor in `listed` that no other extra screen
/// holds, for the extra screen at `index`.
fn free_monitor(
    listed: &[Listed],
    monitors: &[Monitor],
    index: usize,
) -> Result<String, CaptureError> {
    let chosen = choose_monitor(monitors, index).ok_or_else(|| {
        CaptureError::Unavailable(format!(
            "every monitor of the virtual display driver is in use ({} there, {MONITORS} wanted)",
            monitors.len()
        ))
    })?;
    device_of(listed, chosen)
        .map(str::to_owned)
        .ok_or_else(|| failed("the virtual monitor went away"))
}

/// Waits up to a few seconds until the driver has `count` monitors.
fn wait_for_monitors(count: usize) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while find_monitors().len() < count && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Waits until monitor `device` is on the desktop.
fn wait_until_attached(device: &str) -> Result<(), CaptureError> {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if find_monitors()
            .iter()
            .any(|m| m.device == device && m.attached)
        {
            return Ok(());
        }
        if Instant::now() > deadline {
            return Err(failed("the virtual monitor didn't appear"));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

impl Drop for WindowsVirtualDisplay {
    /// Takes its own monitor off the desktop, not another tablet's, and
    /// lets it go. Windows moves the windows on it to the other monitors.
    fn drop(&mut self) {
        let mut driver = driver_lock();
        let attached = find_monitors()
            .iter()
            .any(|m| m.device == self.device && m.attached);
        if attached && let Err(e) = detach(&self.device) {
            tracing::warn!("virtual display driver: {e}");
        }
        driver.owned.remove(&self.device);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attached(device: &str) -> bool {
        find_monitors()
            .iter()
            .any(|m| m.device == device && m.attached)
    }

    /// Needs the driver installed (`--install-virtual-display`) and changes
    /// the displays. On Windows:
    /// `cargo test -p ib-capture -- --ignored a_virtual_monitor_appears`.
    #[test]
    #[ignore = "needs the virtual display driver"]
    fn a_virtual_monitor_appears_and_goes_away() {
        assert!(WindowsVirtualDisplay::supported());
        let display = WindowsVirtualDisplay::new(0, 1920, 1088, (1920, 1088), true).unwrap();
        let listed = crate::windows_displays().unwrap();
        let ours = listed
            .iter()
            .find(|d| d.id == u64::from(display.id()))
            .unwrap();
        assert_eq!((ours.bounds.width, ours.bounds.height), (1920, 1088));
        let device = display.device.clone();
        drop(display);
        let gone = (0..50).any(|_| {
            std::thread::sleep(Duration::from_millis(200));
            !attached(&device)
        });
        assert!(gone, "the virtual monitor stayed");
    }

    /// Two tablets' extra screens at once: two monitors, one right and one
    /// left of the computer's, and dropping one leaves the other where it
    /// was. Needs the driver installed; an install by an older version is
    /// moved to two monitors by the first screen (one driver reload).
    /// Changes the displays. On Windows:
    /// `cargo test -p ib-capture -- --ignored two_virtual_monitors`.
    #[test]
    #[ignore = "needs the virtual display driver"]
    fn two_virtual_monitors_live_side_by_side() {
        let first = WindowsVirtualDisplay::new(0, 1920, 1088, (1920, 1088), true).unwrap();
        let second = WindowsVirtualDisplay::new(1, 1200, 1920, (1200, 1920), true).unwrap();
        assert_ne!(first.id(), second.id());
        let at = |display: &WindowsVirtualDisplay| {
            let name: Vec<u16> = display.device.encode_utf16().chain([0]).collect();
            current_region(&name).unwrap()
        };
        let (a, b) = (at(&first), at(&second));
        assert!(a.x > 0 && b.x < 0, "{a:?} {b:?}");
        assert_eq!((b.width, b.height), (1200, 1920));
        let kept = first.device.clone();
        drop(second);
        std::thread::sleep(Duration::from_secs(1));
        assert!(
            attached(&kept),
            "dropping one extra screen took the other away"
        );
        assert_eq!(at(&first), a, "the other extra screen moved");
    }
}

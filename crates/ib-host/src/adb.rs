//! Advanced option `--adb`: the tablet over a USB cable without tethering.
//!
//! `adb reverse tcp:P tcp:P` makes port P on the tablet's loopback reach
//! port P on this computer through the cable. The app tries `127.0.0.1`
//! over TCP before anything else, so a tablet with USB debugging on
//! connects through the cable by itself. This is the USB path on macOS,
//! which can't use the tablet's RNDIS tethering. adb carries TCP only, so
//! the session runs on the TCP fallback.
//!
//! Needs Android's platform tools (adb) and USB debugging on the tablet.

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::PathBuf;

/// What to tell the user when adb is wanted but not found.
pub const NOT_FOUND: &str = "adb not found. Install Android's platform tools and put adb on the PATH \
     (or set ANDROID_HOME).";

/// Where adb usually is, after `PATH`.
fn adb_candidates() -> Vec<PathBuf> {
    adb_candidates_with(|name| std::env::var_os(name))
}

/// [`adb_candidates`] with the environment variables from `var`. A Mac app
/// started from the Finder doesn't get the shell's `PATH`, so Homebrew's
/// folders are listed too.
fn adb_candidates_with(var: impl Fn(&str) -> Option<OsString>) -> Vec<PathBuf> {
    let exe = if cfg!(windows) { "adb.exe" } else { "adb" };
    let mut dirs: Vec<PathBuf> = ["ANDROID_HOME", "ANDROID_SDK_ROOT"]
        .iter()
        .filter_map(|name| var(name))
        .map(|sdk| PathBuf::from(sdk).join("platform-tools"))
        .collect();
    if let Some(local) = var("LOCALAPPDATA") {
        let local = PathBuf::from(local).join("Android");
        dirs.push(local.join("Sdk").join("platform-tools"));
        dirs.push(local.join("platform-tools"));
    }
    if let Some(home) = var("HOME") {
        let home = PathBuf::from(home);
        dirs.push(home.join("Library/Android/sdk/platform-tools"));
        dirs.push(home.join("Android/Sdk/platform-tools"));
    }
    if cfg!(target_os = "macos") {
        dirs.push(PathBuf::from("/opt/homebrew/bin"));
        dirs.push(PathBuf::from("/usr/local/bin"));
    }
    let mut all = vec![PathBuf::from(exe)];
    all.extend(dirs.into_iter().map(|d| d.join(exe)));
    all
}

/// The first adb that runs.
pub fn find_adb() -> Option<PathBuf> {
    adb_candidates().into_iter().find(|adb| {
        crate::process::command(adb)
            .arg("version")
            .output()
            .is_ok_and(|o| o.status.success())
    })
}

/// Serial numbers of the devices `adb devices` lists as ready.
fn ready_devices(listing: &str) -> Vec<String> {
    listing
        .lines()
        .skip_while(|l| !l.starts_with("List of devices"))
        .skip(1)
        .filter_map(|l| {
            let mut parts = l.split_whitespace();
            let serial = parts.next()?;
            (parts.next() == Some("device")).then(|| serial.to_owned())
        })
        .collect()
}

/// One pass: sets up `adb reverse` for tablets with USB debugging that
/// `known` doesn't list yet, and returns the tablets now set up (a tablet
/// unplugged and plugged in again needs it again). Blocks on adb.
pub(crate) fn reverse_new(
    adb: &std::path::Path,
    port: u16,
    known: &HashSet<String>,
) -> HashSet<String> {
    let spec = format!("tcp:{port}");
    let listing = crate::process::command(adb).arg("devices").output();
    let devices = listing.map_or_else(
        |_| Vec::new(),
        |o| ready_devices(&String::from_utf8_lossy(&o.stdout)),
    );
    let mut reversed: HashSet<String> = known
        .iter()
        .filter(|s| devices.contains(s))
        .cloned()
        .collect();
    for serial in devices {
        if reversed.contains(&serial) {
            continue;
        }
        let done = crate::process::command(adb)
            .args(["-s", &serial, "reverse", &spec, &spec])
            .output()
            .is_ok_and(|o| o.status.success());
        if done {
            tracing::info!(%serial, "tablet on USB through adb: it connects over the cable");
            reversed.insert(serial);
        } else {
            tracing::debug!(%serial, "adb reverse failed (USB debugging not allowed yet?)");
        }
    }
    reversed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_ready_devices_are_listed() {
        let listing = "* daemon started successfully\n\
                       List of devices attached\n\
                       HA1B2C3D\tdevice\n\
                       emulator-5554\toffline\n\
                       XYZ987\tunauthorized\n\
                       R5CT\tdevice usb:1-1 product:x model:TB331FC\n\n";
        assert_eq!(ready_devices(listing), ["HA1B2C3D", "R5CT"]);
        assert_eq!(ready_devices(""), Vec::<String>::new());
    }

    #[test]
    fn adb_is_looked_for_on_the_path_first_then_in_the_sdk() {
        let all = adb_candidates_with(|name| (name == "ANDROID_HOME").then(|| "/sdk".into()));
        let exe = if cfg!(windows) { "adb.exe" } else { "adb" };
        assert_eq!(all[0], PathBuf::from(exe));
        assert_eq!(all[1], PathBuf::from("/sdk/platform-tools").join(exe));
    }

    /// A Mac app started from the Finder doesn't get the shell's `PATH`.
    #[cfg(target_os = "macos")]
    #[test]
    fn homebrew_adb_is_found_without_the_shell_path() {
        let all = adb_candidates_with(|_| None);
        assert!(
            all.contains(&PathBuf::from("/opt/homebrew/bin/adb")),
            "{all:?}"
        );
        assert!(
            all.contains(&PathBuf::from("/usr/local/bin/adb")),
            "{all:?}"
        );
    }
}

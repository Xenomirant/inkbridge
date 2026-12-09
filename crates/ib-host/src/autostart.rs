//! Starting the background host at login, for the user only, without
//! admin rights (ADR-0016): `inkbridge-host --install-service`.
//!
//! - Windows: a value in `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`
//!   that starts `inkbridge-hostw.exe --background` (no console window);
//! - macOS: a LaunchAgent, `~/Library/LaunchAgents/org.inkbridge.host.plist`;
//! - Linux: a systemd user unit, `~/.config/systemd/user/inkbridge.service`,
//!   tied to the graphical session; without systemd, an XDG autostart entry.
//!
//! The app's own "Start with this computer" is separate (the tray app at
//! login); when both start, the second finds the first and leaves.

use std::path::{Path, PathBuf};

/// How the background host is started at login on this computer.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Installed {
    /// Where the OS keeps it, for messages.
    pub place: String,
    /// The program it starts.
    pub program: PathBuf,
}

/// The program that runs in the background: on Windows the console-less
/// `inkbridge-hostw.exe` beside this one, if present.
pub fn background_program() -> anyhow::Result<PathBuf> {
    let me = std::env::current_exe()?;
    #[cfg(windows)]
    {
        let hostw = me.with_file_name("inkbridge-hostw.exe");
        if hostw.exists() {
            return Ok(hostw);
        }
        tracing::warn!(
            "{} is missing: the background host will open a console window",
            hostw.display()
        );
    }
    Ok(me)
}

/// The argument that runs the host in the background.
pub const BACKGROUND_FLAG: &str = "--background";

/// Starts the background host now, detached from this process.
pub fn start_background() -> anyhow::Result<()> {
    let program = background_program()?;
    let mut command = crate::process::command(&program);
    command
        .arg(BACKGROUND_FLAG)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        /// `DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW`:
        /// it outlives this console and Ctrl+C in it.
        const FLAGS: u32 = 0x0000_0008 | 0x0000_0200 | 0x0800_0000;
        command.creation_flags(FLAGS);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Its own process group: Ctrl+C in this terminal doesn't reach it.
        command.process_group(0);
    }
    #[cfg(windows)]
    keep_std_handles_from_children();
    command.spawn()?;
    Ok(())
}

/// Stops this process's stdin, stdout and stderr being inherited by the
/// processes it starts. Windows hands a child every inheritable handle,
/// not only the three it is given: the background host would hold the
/// caller's output pipe open, and a shell or agent reading this program's
/// output would wait for it forever. This program exits right after.
#[cfg(windows)]
fn keep_std_handles_from_children() {
    use windows::Win32::Foundation::{HANDLE_FLAG_INHERIT, HANDLE_FLAGS, SetHandleInformation};
    use windows::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: GetStdHandle returns this process's handle (or an error
        // or null, skipped); clearing its inherit flag changes nothing else.
        unsafe {
            if let Ok(handle) = GetStdHandle(which)
                && !handle.is_invalid()
                && !handle.0.is_null()
            {
                let _ = SetHandleInformation(handle, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0));
            }
        }
    }
}

/// Starts the background host at every login from now on, and now.
pub fn install() -> anyhow::Result<Installed> {
    let program = background_program()?;
    let place = os::install(&program)?;
    Ok(Installed { place, program })
}

/// Stops starting the background host at login. Doesn't stop a running
/// one.
pub fn remove() -> anyhow::Result<()> {
    os::remove()
}

/// How the background host is started at login, if it is.
pub fn installed() -> Option<Installed> {
    os::installed()
}

/// The LaunchAgent's label and file name.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const LAUNCH_AGENT: &str = "org.inkbridge.host";

/// The LaunchAgent for `program`: started at login in the user's GUI
/// session, and again if it crashes (not when it exits normally: stopped,
/// or another host already ran).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn launch_agent(program: &Path) -> plist::Value {
    let mut keep_alive = plist::Dictionary::new();
    keep_alive.insert("SuccessfulExit".into(), false.into());
    let mut d = plist::Dictionary::new();
    d.insert("Label".into(), LAUNCH_AGENT.into());
    d.insert(
        "ProgramArguments".into(),
        plist::Value::Array(vec![
            program.display().to_string().into(),
            BACKGROUND_FLAG.into(),
        ]),
    );
    d.insert("RunAtLoad".into(), true.into());
    d.insert("KeepAlive".into(), keep_alive.into());
    d.insert("LimitLoadToSessionType".into(), "Aqua".into());
    // Latency first: not throttled as a background job.
    d.insert("ProcessType".into(), "Interactive".into());
    d.into()
}

/// The systemd user unit for `program`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn systemd_unit(program: &Path) -> String {
    format!(
        "[Unit]\n\
         Description=Inkbridge host (the pen tablet as a pen display)\n\
         Documentation=https://github.com/Xenomirant/inkbridge/blob/main/docs/agents.md\n\
         PartOf=graphical-session.target\n\
         After=graphical-session.target\n\
         \n\
         [Service]\n\
         ExecStart=\"{}\" {BACKGROUND_FLAG}\n\
         Restart=on-failure\n\
         RestartSec=3\n\
         \n\
         [Install]\n\
         WantedBy=graphical-session.target\n",
        program.display()
    )
}

/// The XDG autostart entry for `program`, where systemd isn't the user's
/// service manager.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn xdg_autostart(program: &Path) -> String {
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Inkbridge (background)\n\
         Comment=The pen tablet as a pen display\n\
         Exec=\"{}\" {BACKGROUND_FLAG}\n\
         NoDisplay=true\n\
         X-GNOME-Autostart-enabled=true\n",
        program.display()
    )
}

/// The `Run` value for `program`.
#[cfg_attr(not(windows), allow(dead_code))]
fn run_value(program: &Path) -> String {
    format!("\"{}\" {BACKGROUND_FLAG}", program.display())
}

#[cfg(windows)]
mod os {
    use std::path::{Path, PathBuf};

    use windows::Win32::System::Registry::{
        HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
    };
    use windows::core::HSTRING;

    use super::Installed;

    const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    /// Not "Inkbridge": that is the app's own autostart.
    const VALUE: &str = "Inkbridge background host";

    fn place() -> String {
        format!(r"HKCU\{RUN}\{VALUE}")
    }

    pub fn install(program: &Path) -> anyhow::Result<String> {
        let data: Vec<u16> = super::run_value(program)
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let bytes = u32::try_from(data.len() * 2)?;
        // SAFETY: the key and value names are live HSTRINGs; `data` is a
        // NUL-terminated UTF-16 string of `bytes` bytes, as REG_SZ needs.
        unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                &HSTRING::from(RUN),
                &HSTRING::from(VALUE),
                REG_SZ.0,
                Some(data.as_ptr().cast()),
                bytes,
            )
            .ok()?;
        }
        Ok(place())
    }

    pub fn remove() -> anyhow::Result<()> {
        // SAFETY: live HSTRINGs for the key and value names.
        let result = unsafe {
            RegDeleteKeyValueW(
                HKEY_CURRENT_USER,
                &HSTRING::from(RUN),
                &HSTRING::from(VALUE),
            )
        };
        // Not there: nothing to remove.
        if result.is_err() && result != windows::Win32::Foundation::ERROR_FILE_NOT_FOUND {
            result.ok()?;
        }
        Ok(())
    }

    pub fn installed() -> Option<Installed> {
        let mut buf = vec![0u16; 2048];
        let mut bytes = u32::try_from(buf.len() * 2).ok()?;
        // SAFETY: `buf` has room for `bytes` bytes, which the call updates;
        // the names are live HSTRINGs.
        let result = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                &HSTRING::from(RUN),
                &HSTRING::from(VALUE),
                RRF_RT_REG_SZ,
                None,
                Some(buf.as_mut_ptr().cast()),
                Some(&mut bytes),
            )
        };
        if result.is_err() {
            return None;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let value = String::from_utf16_lossy(&buf[..len]);
        let program = value
            .strip_prefix('"')
            .and_then(|v| v.split_once('"'))
            .map_or_else(|| PathBuf::from(&value), |(p, _)| PathBuf::from(p));
        Some(Installed {
            place: place(),
            program,
        })
    }
}

#[cfg(target_os = "macos")]
mod os {
    use std::path::{Path, PathBuf};

    use super::{Installed, LAUNCH_AGENT};

    fn plist_path() -> anyhow::Result<PathBuf> {
        let home = std::env::var_os("HOME").ok_or_else(|| anyhow::anyhow!("no HOME"))?;
        Ok(PathBuf::from(home)
            .join("Library/LaunchAgents")
            .join(format!("{LAUNCH_AGENT}.plist")))
    }

    fn domain() -> String {
        // SAFETY: getuid has no preconditions and can't fail.
        format!("gui/{}", unsafe { libc::getuid() })
    }

    fn launchctl(args: &[&str]) -> std::io::Result<std::process::Output> {
        std::process::Command::new("launchctl").args(args).output()
    }

    pub fn install(program: &Path) -> anyhow::Result<String> {
        let path = plist_path()?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        super::launch_agent(program).to_file_xml(&path)?;
        // Reloaded if it was there, so a new program path takes effect.
        let service = format!("{}/{LAUNCH_AGENT}", domain());
        let _ = launchctl(&["bootout", &service]);
        let out = launchctl(&["bootstrap", &domain(), &path.display().to_string()])?;
        anyhow::ensure!(
            out.status.success(),
            "launchctl bootstrap: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(path.display().to_string())
    }

    pub fn remove() -> anyhow::Result<()> {
        let path = plist_path()?;
        let _ = launchctl(&["bootout", &format!("{}/{LAUNCH_AGENT}", domain())]);
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    pub fn installed() -> Option<Installed> {
        let path = plist_path().ok()?;
        let value = plist::Value::from_file(&path).ok()?;
        let program = value
            .as_dictionary()?
            .get("ProgramArguments")?
            .as_array()?
            .first()?
            .as_string()?
            .into();
        Some(Installed {
            place: path.display().to_string(),
            program,
        })
    }
}

#[cfg(target_os = "linux")]
mod os {
    use std::path::{Path, PathBuf};

    use super::Installed;

    const UNIT: &str = "inkbridge.service";

    fn config_home() -> anyhow::Result<PathBuf> {
        if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").filter(|d| !d.is_empty()) {
            return Ok(dir.into());
        }
        let home = std::env::var_os("HOME").ok_or_else(|| anyhow::anyhow!("no HOME"))?;
        Ok(PathBuf::from(home).join(".config"))
    }

    fn unit_path() -> anyhow::Result<PathBuf> {
        Ok(config_home()?.join("systemd/user").join(UNIT))
    }

    fn desktop_path() -> anyhow::Result<PathBuf> {
        Ok(config_home()?.join("autostart/inkbridge-host.desktop"))
    }

    fn systemctl(args: &[&str]) -> std::io::Result<std::process::Output> {
        std::process::Command::new("systemctl")
            .arg("--user")
            .args(args)
            .output()
    }

    /// Whether the user has a systemd service manager to talk to.
    fn has_systemd() -> bool {
        systemctl(&["show-environment"]).is_ok_and(|o| o.status.success())
    }

    fn write(path: &Path, text: &str) -> anyhow::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, text)?;
        Ok(())
    }

    pub fn install(program: &Path) -> anyhow::Result<String> {
        if !has_systemd() {
            let path = desktop_path()?;
            write(&path, &super::xdg_autostart(program))?;
            super::start_background()?;
            return Ok(path.display().to_string());
        }
        let path = unit_path()?;
        write(&path, &super::systemd_unit(program))?;
        for args in [&["daemon-reload"][..], &["enable", "--now", UNIT]] {
            let out = systemctl(args)?;
            anyhow::ensure!(
                out.status.success(),
                "systemctl --user {}: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(path.display().to_string())
    }

    pub fn remove() -> anyhow::Result<()> {
        let unit = unit_path()?;
        if unit.exists() {
            let _ = systemctl(&["disable", UNIT]);
            std::fs::remove_file(&unit)?;
            let _ = systemctl(&["daemon-reload"]);
        }
        match std::fs::remove_file(desktop_path()?) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    pub fn installed() -> Option<Installed> {
        for path in [unit_path().ok()?, desktop_path().ok()?] {
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let program = text
                .lines()
                .find_map(|l| {
                    l.strip_prefix("ExecStart=")
                        .or_else(|| l.strip_prefix("Exec="))
                })
                .and_then(|l| l.strip_prefix('"'))
                .and_then(|l| l.split_once('"'))
                .map(|(p, _)| PathBuf::from(p))?;
            return Some(Installed {
                place: path.display().to_string(),
                program,
            });
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_os_starts_the_program_in_the_background() {
        let program = Path::new("/opt/ink bridge/inkbridge-host");
        let unit = systemd_unit(program);
        assert!(unit.contains("ExecStart=\"/opt/ink bridge/inkbridge-host\" --background\n"));
        assert!(unit.contains("WantedBy=graphical-session.target"));
        assert!(unit.contains("Restart=on-failure"));
        assert!(
            xdg_autostart(program).contains("Exec=\"/opt/ink bridge/inkbridge-host\" --background")
        );
        assert_eq!(
            run_value(Path::new(r"C:\Users\a b\inkbridge-hostw.exe")),
            r#""C:\Users\a b\inkbridge-hostw.exe" --background"#
        );
        let agent = launch_agent(program);
        let d = agent.as_dictionary().unwrap();
        assert_eq!(d["Label"].as_string(), Some("org.inkbridge.host"));
        let args = d["ProgramArguments"].as_array().unwrap();
        assert_eq!(args[0].as_string(), Some("/opt/ink bridge/inkbridge-host"));
        assert_eq!(args[1].as_string(), Some("--background"));
        assert_eq!(d["RunAtLoad"].as_boolean(), Some(true));
        // Exiting normally (stopped, or another host ran) isn't restarted.
        assert_eq!(
            d["KeepAlive"].as_dictionary().unwrap()["SuccessfulExit"].as_boolean(),
            Some(false)
        );
    }
}

//! Child processes (adb, PowerShell, …) without a console window.
//!
//! The desktop app is a Windows GUI program, so every console program it
//! starts would open a console window of its own, `adb devices` once a
//! second among them. [`command`] starts them without one.

use std::ffi::OsStr;
use std::process::Command;

/// [`Command::new`] for a program that must not open a console window.
pub fn command(program: impl AsRef<OsStr>) -> Command {
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        /// `CREATE_NO_WINDOW` from the Win32 process creation flags.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_runs_the_program_given() {
        let mut c = command("adb");
        c.arg("devices");
        assert_eq!(c.get_program(), "adb");
        assert_eq!(c.get_args().collect::<Vec<_>>(), ["devices"]);
    }
}

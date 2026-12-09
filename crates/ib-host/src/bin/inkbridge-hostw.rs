//! `inkbridge-hostw`: `inkbridge-host` without a console window, for
//! starting in the background on Windows (as `pythonw`, `javaw`); given
//! no arguments it runs in the background. Its output goes nowhere: use
//! `inkbridge-host` for everything else.
#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() -> std::process::ExitCode {
    ib_host::cli::main(true)
}

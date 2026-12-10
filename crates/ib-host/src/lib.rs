//! Inkbridge desktop host.
//!
//! Composition root: wires transport, session and pen injection together.
//! The pen path runs on its own high-priority OS thread ([`pen_thread`]), fed
//! through a channel, so async scheduling never delays injection.

pub mod adb;
pub mod autostart;
pub mod cli;
pub mod clock;
pub mod control;
pub mod displays;
// Built for tests everywhere: file names and moves only.
#[cfg(any(all(target_os = "linux", feature = "wayland"), test))]
pub mod extra_tokens;
pub mod firewall;
pub mod idle;
pub mod leftovers;
pub mod links;
pub mod logfile;
// Built for tests everywhere: its routing runs on fakes.
#[cfg(any(all(target_os = "linux", feature = "wayland"), test))]
pub mod linux_sink;
pub mod pairing_page;
pub mod pen_thread;
pub mod platform;
pub mod problems;
pub mod process;
pub mod scroll;
#[cfg(all(target_os = "linux", feature = "wayland", feature = "vaapi"))]
pub mod selftest;
pub mod server;
pub mod service;
pub mod settings;
pub mod storage;
pub mod touch;
pub mod usb;
pub mod usbmux;
pub mod user_path;
#[cfg(windows)]
mod vdd_device;
#[cfg(windows)]
pub mod vdd_setup;
pub mod video;
#[cfg(all(target_os = "linux", feature = "wayland"))]
pub mod wayland;

pub use problems::{HostProblem, ProblemKind, Problems, Runner};
pub use server::{Host, HostConfig, HostStatus, TabletStatus};

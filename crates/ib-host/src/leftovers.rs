//! Extra screens a host left on the desktop when it crashed or was killed.
//!
//! A starting host takes the driver's monitors that no extra screen of its
//! own holds off the desktop. A monitor another host process still shows
//! as a tablet's extra screen looks the same from here, so the clean-up
//! runs only in the only host: the one that serves the control endpoint
//! (ADR-0016, binding it is the single-instance check). The command line
//! and the app serve it before they start the host and say so
//! ([`LeftoverScreens::serving`]). The endpoint is per user (on Windows a
//! pipe named after the user, the same in all their sign-in sessions), so
//! hosts of two different users may still see each other's monitors.

/// What a starting host does about extra screens left on the desktop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LeftoverScreens {
    /// Takes them off the desktop. Only for the host that serves the
    /// control endpoint: no other host runs, so no other extra screen
    /// is on the desktop.
    CleanUp,
    /// Leaves the displays alone: another host may run (or nobody said),
    /// and tests, which must never change the displays of the computer
    /// they run on.
    #[default]
    Leave,
}

impl LeftoverScreens {
    /// For a host whose runner serves the control endpoint (`true`) or
    /// doesn't: another host has it, or it couldn't be served.
    pub fn serving(endpoint: bool) -> Self {
        if endpoint { Self::CleanUp } else { Self::Leave }
    }
}

/// The OS side of the clean-up, behind a trait so the decision can be
/// tested without touching the displays.
pub trait StartupDisplays {
    /// Takes the extra screens no extra screen of this process holds off
    /// the desktop.
    fn detach_leftovers(&mut self) -> Result<(), String>;
}

/// What [`clean_up`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CleanUp {
    /// Took the leftovers off the desktop.
    Detached,
    /// Tablets start as an extra screen (`--extend`): the screen stays.
    Extending,
    /// Asked to leave the displays alone.
    Left,
    /// The OS refused.
    Failed(String),
}

/// Cleans up after a host that crashed, through `os`. `extending`: tablets
/// start as an extra screen, so the driver's monitor stays.
pub fn clean_up(choice: LeftoverScreens, os: &mut dyn StartupDisplays, extending: bool) -> CleanUp {
    if choice == LeftoverScreens::Leave {
        return CleanUp::Left;
    }
    if extending {
        return CleanUp::Extending;
    }
    match os.detach_leftovers() {
        Ok(()) => CleanUp::Detached,
        Err(e) => CleanUp::Failed(e),
    }
}

/// Cleans up through the OS and logs what it left or what failed.
pub fn at_startup(choice: LeftoverScreens, extending: bool) {
    match clean_up(choice, &mut Os, extending) {
        CleanUp::Failed(e) => tracing::warn!("virtual display: {e}"),
        CleanUp::Left if cfg!(windows) => tracing::info!(
            "not the only host (the control endpoint isn't served here): \
             extra screens on the desktop stay"
        ),
        CleanUp::Detached if cfg!(windows) => tracing::info!(
            "the only host: took extra screens a previous host left off the desktop, if any"
        ),
        CleanUp::Detached | CleanUp::Extending | CleanUp::Left => {}
    }
}

/// This computer's displays. Only Windows leaves a monitor behind (the
/// virtual display driver's); elsewhere an extra screen ends with its host.
struct Os;

impl StartupDisplays for Os {
    fn detach_leftovers(&mut self) -> Result<(), String> {
        #[cfg(windows)]
        {
            ib_capture::detach_virtual_monitor().map_err(|e| e.to_string())
        }
        #[cfg(not(windows))]
        {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records what the clean-up asked of the OS.
    #[derive(Default)]
    struct Fake {
        refuse: bool,
        detached: usize,
    }

    impl StartupDisplays for Fake {
        fn detach_leftovers(&mut self) -> Result<(), String> {
            self.detached += 1;
            if self.refuse {
                Err("refused".into())
            } else {
                Ok(())
            }
        }
    }

    /// Asked to, the host takes the leftovers off the desktop.
    #[test]
    fn clean_up_detaches_the_leftovers() {
        let mut os = Fake::default();
        assert_eq!(
            clean_up(LeftoverScreens::CleanUp, &mut os, false),
            CleanUp::Detached
        );
        assert_eq!(os.detached, 1);
    }

    /// `--extend`: tablets start as an extra screen, so its monitor stays.
    #[test]
    fn extending_keeps_the_monitor() {
        let mut os = Fake::default();
        assert_eq!(
            clean_up(LeftoverScreens::CleanUp, &mut os, true),
            CleanUp::Extending
        );
        assert_eq!(os.detached, 0);
    }

    /// Tests leave the displays alone: the OS is not asked anything.
    #[test]
    fn leave_never_asks_the_os() {
        let mut os = Fake::default();
        assert_eq!(
            clean_up(LeftoverScreens::Leave, &mut os, false),
            CleanUp::Left
        );
        assert_eq!(os.detached, 0);
    }

    /// Only a host that serves the control endpoint is the only host
    /// (ADR-0016), so only it may take the leftovers off the desktop. One
    /// that doesn't (another host has it, or it couldn't be served), and
    /// any caller that doesn't say, leaves them.
    #[test]
    fn only_the_endpoint_holder_cleans_up() {
        assert_eq!(LeftoverScreens::default(), LeftoverScreens::Leave);
        assert_eq!(LeftoverScreens::serving(true), LeftoverScreens::CleanUp);
        assert_eq!(LeftoverScreens::serving(false), LeftoverScreens::Leave);
    }

    /// A refusal is reported, not fatal.
    #[test]
    fn a_refusal_is_reported() {
        let mut os = Fake {
            refuse: true,
            ..Fake::default()
        };
        assert_eq!(
            clean_up(LeftoverScreens::CleanUp, &mut os, false),
            CleanUp::Failed("refused".into())
        );
    }
}

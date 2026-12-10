//! What keeps the host from working fully, with what the user can do about
//! it: the window and the tray show it, the command line prints it
//! ([`HostStatus::problems`]).
//!
//! A problem is raised where the host finds it (capture, the encoder, the
//! pen backend, the desktop's portal) and cleared when it is solved: the
//! ones of a session ([`ProblemKind::per_session`]), kept apart for each
//! session, when its capture works again or it ends, a missing
//! permission that applies at once when the OS grants it
//! ([`Problems::recheck`]), one that needs a restart once the work it
//! blocked succeeds.

use std::sync::{Arc, Mutex};

use crate::HostStatus;
use crate::pen_thread::SessionId;

/// Who runs the host: the fixes name what the user allows in the OS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Runner {
    /// `inkbridge-host` in a terminal: macOS asks on behalf of the
    /// terminal app.
    #[default]
    Cli,
    /// The Inkbridge app.
    App,
    /// `inkbridge-host --background`, started at login or by an agent: the
    /// OS asks on behalf of `inkbridge-host` itself.
    Background,
}

impl Runner {
    /// What the OS lists for the user to allow.
    fn allowed_app(self) -> &'static str {
        match self {
            Self::App => "Inkbridge",
            Self::Cli => "the app that runs inkbridge-host (your terminal app)",
            Self::Background => "inkbridge-host",
        }
    }

    /// How to start the host again.
    fn restart(self) -> &'static str {
        match self {
            Self::App => "quit Inkbridge and open it again",
            Self::Cli => "start inkbridge-host again",
            Self::Background => "run `inkbridge-host --restart`",
        }
    }
}

/// The kinds of problem, at most one of each at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ProblemKind {
    /// The tablet waits for the screen to be chosen in macOS's picker
    /// (ADR-0020).
    ChooseScreen,
    /// macOS hasn't allowed screen recording.
    ScreenRecording,
    /// macOS hasn't allowed posting input (Accessibility).
    Accessibility,
    /// The pen can't reach the computer.
    PenInjection,
    /// The screen can't be captured.
    ScreenCapture,
    /// The desktop's screen-sharing portal (Wayland) didn't start.
    WaylandPortal,
    /// The hardware encoder failed: the CPU encodes, with more delay.
    SoftwareEncoder,
}

impl ProblemKind {
    /// Every kind, for looking one up by [`id`](Self::id).
    pub const ALL: [Self; 7] = [
        Self::ChooseScreen,
        Self::ScreenRecording,
        Self::Accessibility,
        Self::PenInjection,
        Self::ScreenCapture,
        Self::WaylandPortal,
        Self::SoftwareEncoder,
    ];

    /// A stable name, for a user interface to refer to the kind.
    pub fn id(self) -> &'static str {
        match self {
            Self::ChooseScreen => "choose-screen",
            Self::ScreenRecording => "screen-recording",
            Self::Accessibility => "accessibility",
            Self::PenInjection => "pen-injection",
            Self::ScreenCapture => "screen-capture",
            Self::WaylandPortal => "wayland-portal",
            Self::SoftwareEncoder => "software-encoder",
        }
    }

    /// The kind named `id`.
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.id() == id)
    }

    /// Whether it belongs to a session: each session has its own, cleared
    /// when the session ends (the next one tries again).
    pub fn per_session(self) -> bool {
        matches!(
            self,
            Self::ChooseScreen | Self::ScreenCapture | Self::SoftwareEncoder
        )
    }

    /// The pane of macOS System Settings where the user fixes it.
    pub fn settings_url(self) -> Option<&'static str> {
        match self {
            Self::ScreenRecording => Some(
                "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture",
            ),
            Self::Accessibility => Some(
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility",
            ),
            _ => None,
        }
    }

    /// Whether the fix takes effect only once the host starts again.
    pub fn needs_restart(self) -> bool {
        matches!(
            self,
            Self::ScreenRecording | Self::PenInjection | Self::WaylandPortal
        )
    }
}

/// Something that keeps the host from working fully.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostProblem {
    pub kind: ProblemKind,
    /// What doesn't work, as a sentence.
    pub summary: String,
    /// What the user can do about it.
    pub fix: String,
}

impl HostProblem {
    /// macOS hasn't allowed `runner` to record the screen.
    pub fn screen_recording(runner: Runner) -> Self {
        Self {
            kind: ProblemKind::ScreenRecording,
            summary: "The tablet can't show this screen: macOS hasn't allowed screen recording."
                .into(),
            fix: format!(
                "Allow {} in System Settings > Privacy & Security > Screen & System Audio \
                 Recording, then {}. Inkbridge only shows the screen on your tablet: no audio, \
                 nothing is stored.",
                runner.allowed_app(),
                runner.restart()
            ),
        }
    }

    /// macOS hasn't allowed `runner` to post input.
    pub fn accessibility(runner: Runner) -> Self {
        Self {
            kind: ProblemKind::Accessibility,
            summary: format!(
                "The pen can't move the pointer: macOS hasn't allowed {} to control the \
                 computer.",
                runner.allowed_app()
            ),
            fix: format!(
                "Allow {} in System Settings > Privacy & Security > Accessibility. If the pen \
                 still does nothing afterwards, {}.",
                runner.allowed_app(),
                runner.restart()
            ),
        }
    }

    /// The tablet waits for the screen to be chosen in macOS's picker;
    /// `detail` says which display and how (the capture backend's message).
    pub fn choose_screen(detail: &str) -> Self {
        let mut fix = detail.to_owned();
        if let Some(first) = fix.get(..1) {
            fix.replace_range(..1, &first.to_uppercase());
        }
        Self {
            kind: ProblemKind::ChooseScreen,
            summary: "The tablet is waiting for you to choose the screen it shows.".into(),
            fix: format!(
                "{fix}. The pen works meanwhile. To skip this, turn on \"Capture the screen \
                 without asking\" under Advanced."
            ),
        }
    }

    /// The screen can't be captured, for the reason `detail`.
    pub fn screen_capture(detail: &str) -> Self {
        Self {
            kind: ProblemKind::ScreenCapture,
            summary: format!("The tablet can't show this screen ({detail})."),
            fix: "The pen works without the picture. Connect the tablet again, or choose its \
                  display again, to retry; Inkbridge's log has the details."
                .into(),
        }
    }

    /// The pen backend can't be used, for the reason `detail` (the
    /// backend's message, which says what to set up where it knows).
    pub fn pen_injection(runner: Runner, detail: &str) -> Self {
        Self {
            kind: ProblemKind::PenInjection,
            summary: format!("The pen can't reach this computer ({detail})."),
            fix: format!("Once that is fixed, {}.", runner.restart()),
        }
    }

    /// The desktop's screen-sharing portal didn't start (Wayland).
    pub fn wayland_portal(runner: Runner, detail: &str) -> Self {
        Self {
            kind: ProblemKind::WaylandPortal,
            summary: format!("The desktop didn't share the screen with Inkbridge ({detail})."),
            fix: format!(
                "Allow screen sharing when the desktop asks: {}. The desktop needs \
                 xdg-desktop-portal with screen sharing (see docs/linux.md).",
                runner.restart()
            ),
        }
    }

    /// The hardware encoder failed, for the reason `detail`.
    pub fn software_encoder(detail: &str) -> Self {
        Self {
            kind: ProblemKind::SoftwareEncoder,
            summary: format!(
                "The picture is encoded on the CPU, with more delay: the graphics hardware's \
                 encoder didn't work ({detail})."
            ),
            fix: "Update the graphics driver. Inkbridge tries the hardware encoder again at the \
                  next connection."
                .into(),
        }
    }

    /// The hardware encoder kept failing, for the reason `detail`, and is
    /// not tried again before the host restarts (VA-API).
    pub fn software_encoder_until_restart(runner: Runner, detail: &str) -> Self {
        Self {
            fix: format!(
                "Update the graphics driver, then {} to try the hardware encoder again.",
                runner.restart()
            ),
            ..Self::software_encoder(detail)
        }
    }
}

/// Raises and clears the problems in the host's status. Clones share it.
///
/// A handle [`for_session`](Self::for_session) raises that session's own
/// problems ([`ProblemKind::per_session`]) apart from the other sessions':
/// the status shows a kind while any session has it, and a session clears
/// only its own. The other kinds are the host's, whoever raises them.
#[derive(Debug, Clone)]
pub struct Problems {
    status: tokio::sync::watch::Sender<HostStatus>,
    runner: Runner,
    /// The session this handle raises session problems for (`None`: the
    /// host).
    session: Option<SessionId>,
    /// Every problem raised and not cleared, with the session that raised
    /// it, the latest last. The status shows the latest of each kind.
    raised: Arc<Mutex<Raised>>,
}

/// Raised problems, each with the session that raised it (`None`: the
/// host).
type Raised = Vec<(Option<SessionId>, HostProblem)>;

impl Default for Problems {
    fn default() -> Self {
        Self::new(Runner::default())
    }
}

impl Problems {
    /// A fresh status (no tablet, no problems) for a host run by `runner`.
    pub fn new(runner: Runner) -> Self {
        Self {
            status: tokio::sync::watch::Sender::new(HostStatus::default()),
            runner,
            session: None,
            raised: Arc::default(),
        }
    }

    /// The same problems, raising and clearing those of a session for
    /// `session`.
    #[must_use]
    pub fn for_session(&self, session: SessionId) -> Self {
        Self {
            session: Some(session),
            ..self.clone()
        }
    }

    /// The status the problems are part of.
    pub fn status(&self) -> &tokio::sync::watch::Sender<HostStatus> {
        &self.status
    }

    pub fn runner(&self) -> Runner {
        self.runner
    }

    /// Who a problem of `kind` raised here belongs to.
    fn owner(&self, kind: ProblemKind) -> Option<SessionId> {
        self.session.filter(|_| kind.per_session())
    }

    /// Changes the raised problems with `change` and shows the result in
    /// the status. Returns whether the status changed.
    fn update(&self, change: impl FnOnce(&mut Raised)) -> bool {
        let mut raised = self
            .raised
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        change(&mut raised);
        // `ALL` is in the kinds' order: the status lists them sorted.
        let shown: Vec<HostProblem> = ProblemKind::ALL
            .into_iter()
            .filter_map(|kind| raised.iter().rev().find(|(_, p)| p.kind == kind))
            .map(|(_, p)| p.clone())
            .collect();
        self.status.send_if_modified(|s| {
            if s.problems == shown {
                return false;
            }
            s.problems = shown;
            true
        })
    }

    /// Adds `problem`, replacing one of its kind raised by the same owner
    /// (this session, or the host). Returns whether it is news (the status
    /// changed).
    pub fn raise(&self, problem: HostProblem) -> bool {
        let owner = self.owner(problem.kind);
        self.update(|raised| {
            raised.retain(|(by, p)| !(*by == owner && p.kind == problem.kind));
            raised.push((owner, problem));
        })
    }

    /// The problem of `kind` is solved: this session's, or the host's.
    pub fn clear(&self, kind: ProblemKind) {
        let owner = self.owner(kind);
        self.update(|raised| raised.retain(|(by, p)| !(*by == owner && p.kind == kind)));
    }

    /// Whether a problem of `kind` is raised, by any session or the host.
    pub fn has(&self, kind: ProblemKind) -> bool {
        self.status.borrow().problems.iter().any(|p| p.kind == kind)
    }

    /// A session ended: its problems go with it. The other sessions' stay.
    pub fn session_ended(&self) {
        self.update(|raised| {
            raised.retain(|(by, p)| !(*by == self.session && p.kind.per_session()));
        });
    }

    /// Clears the problems `granted` says are solved now (`Some(true)`;
    /// `None`: it can't tell). For missing permissions, which the user
    /// grants outside Inkbridge. One whose fix needs a restart
    /// ([`ProblemKind::needs_restart`]) stays: granted isn't solved yet.
    pub fn recheck(&self, granted: impl Fn(ProblemKind) -> Option<bool>) {
        self.update(|raised| {
            raised.retain(|(_, p)| p.kind.needs_restart() || granted(p.kind) != Some(true));
        });
    }

    /// Screen capture failed with `e`: a missing permission (macOS) or
    /// another reason.
    pub fn capture_failed(&self, e: &anyhow::Error) {
        self.raise(self.capture_problem(e));
    }

    fn capture_problem(&self, e: &anyhow::Error) -> HostProblem {
        let capture = e
            .chain()
            .find_map(|cause| cause.downcast_ref::<ib_capture::CaptureError>());
        match capture {
            Some(ib_capture::CaptureError::NotChosen(detail)) => HostProblem::choose_screen(detail),
            Some(ib_capture::CaptureError::PermissionDenied(_)) if cfg!(target_os = "macos") => {
                HostProblem::screen_recording(self.runner)
            }
            Some(c) => HostProblem::screen_capture(&c.to_string()),
            None => HostProblem::screen_capture(&format!("{e:#}")),
        }
    }

    /// The pen backend failed with `e`. Returns whether that is a problem
    /// of the host's: an event the OS rejected isn't (the session goes on).
    pub fn pen_failed(&self, e: &ib_inject::InjectError) -> bool {
        match e {
            ib_inject::InjectError::PermissionDenied(_) => {
                self.raise(HostProblem::accessibility(self.runner));
            }
            ib_inject::InjectError::Unavailable(why) => {
                self.raise(HostProblem::pen_injection(self.runner, why));
            }
            ib_inject::InjectError::Rejected(_) => return false,
        }
        true
    }
}

/// Whether the OS grants what a problem of `kind` lacks, where it can tell
/// without asking the user and the grant applies at once (macOS
/// Accessibility).
pub fn granted(kind: ProblemKind) -> Option<bool> {
    #[cfg(target_os = "macos")]
    {
        match kind {
            ProblemKind::Accessibility => Some(ib_inject::pen_access_granted()),
            // A Screen Recording grant applies only to a new process, so it
            // isn't solved before a restart even when macOS already reports
            // it: the problem stays (with its restart) until capture works.
            _ => None,
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = kind;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(problems: &Problems) -> Vec<ProblemKind> {
        problems
            .status()
            .borrow()
            .problems
            .iter()
            .map(|p| p.kind)
            .collect()
    }

    #[test]
    fn one_problem_of_each_kind_sorted_and_raised_again_only_when_it_changed() {
        let problems = Problems::default();
        let mut status = problems.status().subscribe();
        assert!(problems.raise(HostProblem::software_encoder("no driver")));
        assert!(problems.raise(HostProblem::screen_capture("no display")));
        assert_eq!(
            kinds(&problems),
            [ProblemKind::ScreenCapture, ProblemKind::SoftwareEncoder]
        );
        status.borrow_and_update();
        assert!(!problems.raise(HostProblem::screen_capture("no display")));
        assert!(
            !status.has_changed().unwrap(),
            "the same problem is no news"
        );
        assert!(problems.raise(HostProblem::screen_capture("display gone")));
        assert_eq!(problems.status().borrow().problems.len(), 2);
        assert!(
            problems.status().borrow().problems[0]
                .summary
                .contains("display gone")
        );
        problems.clear(ProblemKind::ScreenCapture);
        assert_eq!(kinds(&problems), [ProblemKind::SoftwareEncoder]);
    }

    #[test]
    fn a_session_takes_its_problems_along_when_it_ends() {
        let problems = Problems::default();
        problems.raise(HostProblem::screen_capture("no display"));
        problems.raise(HostProblem::software_encoder("no driver"));
        problems.raise(HostProblem::accessibility(Runner::App));
        problems.raise(HostProblem::wayland_portal(Runner::App, "declined"));
        problems.session_ended();
        assert_eq!(
            kinds(&problems),
            [ProblemKind::Accessibility, ProblemKind::WaylandPortal]
        );
    }

    /// With several tablets, a session's capture that works doesn't hide
    /// another's that failed: the problem shows while any session has it.
    #[test]
    fn each_session_clears_only_its_own_problems() {
        let problems = Problems::default();
        let a = problems.for_session(SessionId(1));
        let b = problems.for_session(SessionId(2));
        a.raise(HostProblem::screen_capture("no display"));
        b.raise(HostProblem::software_encoder("no driver"));
        b.raise(HostProblem::screen_capture("display gone"));
        let summary = || problems.status().borrow().problems[0].summary.clone();
        assert!(summary().contains("display gone"), "the latest shows");
        // B's capture works again: A's failure stays.
        b.clear(ProblemKind::ScreenCapture);
        assert_eq!(
            kinds(&problems),
            [ProblemKind::ScreenCapture, ProblemKind::SoftwareEncoder]
        );
        assert!(summary().contains("no display"), "{}", summary());
        b.session_ended();
        assert_eq!(kinds(&problems), [ProblemKind::ScreenCapture]);
        a.session_ended();
        assert_eq!(kinds(&problems), []);
    }

    /// A Screen Recording grant is the process's: a capture that works in
    /// any session solves it, and a session's end doesn't (it needs a
    /// restart).
    #[test]
    fn screen_recording_is_the_hosts_not_a_sessions() {
        let problems = Problems::new(Runner::App);
        let a = problems.for_session(SessionId(1));
        let b = problems.for_session(SessionId(2));
        a.raise(HostProblem::screen_recording(Runner::App));
        a.session_ended();
        assert_eq!(kinds(&problems), [ProblemKind::ScreenRecording]);
        b.clear(ProblemKind::ScreenRecording);
        assert_eq!(kinds(&problems), []);
    }

    #[test]
    fn a_permission_granted_meanwhile_clears_its_problem() {
        let problems = Problems::default();
        problems.raise(HostProblem::accessibility(Runner::Cli));
        problems.raise(HostProblem::pen_injection(Runner::Cli, "no uinput"));
        problems.recheck(|kind| match kind {
            ProblemKind::Accessibility => Some(true),
            _ => None,
        });
        assert_eq!(kinds(&problems), [ProblemKind::PenInjection]);
    }

    /// A Screen Recording grant applies to a new process: until then the
    /// problem, with its "Restart Inkbridge", stays even when macOS
    /// already reports the grant. Capture that works clears it.
    #[test]
    fn a_grant_that_needs_a_restart_keeps_its_problem() {
        let problems = Problems::default();
        problems.raise(HostProblem::screen_recording(Runner::App));
        problems.recheck(|_| Some(true));
        assert_eq!(kinds(&problems), [ProblemKind::ScreenRecording]);
        assert_eq!(granted(ProblemKind::ScreenRecording), None);
    }

    /// The app asks to allow Inkbridge; only the command line mentions the
    /// terminal app, which macOS asks about then.
    #[test]
    fn the_fix_names_who_runs_the_host() {
        for problem in [
            HostProblem::screen_recording(Runner::App),
            HostProblem::accessibility(Runner::App),
        ] {
            assert!(
                problem.fix.starts_with("Allow Inkbridge in "),
                "{}",
                problem.fix
            );
            assert!(!problem.fix.contains("terminal"), "{}", problem.fix);
        }
        assert!(
            HostProblem::screen_recording(Runner::App)
                .fix
                .contains("quit Inkbridge and open it again")
        );
        assert!(
            HostProblem::accessibility(Runner::App)
                .summary
                .contains("allowed Inkbridge")
        );
        let cli = HostProblem::accessibility(Runner::Cli);
        assert!(!cli.summary.contains("Inkbridge"), "{}", cli.summary);
        assert!(cli.summary.contains("your terminal app"), "{}", cli.summary);
        let cli = HostProblem::screen_recording(Runner::Cli);
        assert!(cli.fix.contains("your terminal app"), "{}", cli.fix);
        assert!(
            cli.fix.contains("start inkbridge-host again"),
            "{}",
            cli.fix
        );
    }

    #[test]
    fn errors_become_the_right_problems() {
        let problems = Problems::new(Runner::App);
        let denied = anyhow::Error::new(ib_capture::CaptureError::PermissionDenied("no".into()))
            .context("screen streaming");
        problems.capture_failed(&denied);
        let expected = if cfg!(target_os = "macos") {
            ProblemKind::ScreenRecording
        } else {
            ProblemKind::ScreenCapture
        };
        assert_eq!(kinds(&problems), [expected]);

        let problems = Problems::new(Runner::App);
        let waiting = anyhow::Error::new(ib_capture::CaptureError::NotChosen(
            "choose “Studio Display” in the window macOS shows on this Mac".into(),
        ));
        problems.capture_failed(&waiting);
        assert_eq!(kinds(&problems), [ProblemKind::ChooseScreen]);
        let fix = problems.status().borrow().problems[0].fix.clone();
        assert!(fix.starts_with("Choose “Studio Display”"), "{fix}");
        assert!(fix.contains("without asking"), "{fix}");

        let problems = Problems::new(Runner::App);
        problems.capture_failed(&anyhow::anyhow!("encoder broke"));
        let summary = problems.status().borrow().problems[0].summary.clone();
        assert!(summary.contains("encoder broke"), "{summary}");

        let problems = Problems::new(Runner::App);
        assert!(!problems.pen_failed(&ib_inject::InjectError::Rejected("one event".into())));
        assert!(problems.pen_failed(&ib_inject::InjectError::PermissionDenied("no".into())));
        assert!(problems.pen_failed(&ib_inject::InjectError::Unavailable("no device".into())));
        assert!(
            problems.pen_failed(&ib_inject::InjectError::Unavailable("no device".into())),
            "still a problem when it is no news"
        );
        assert_eq!(
            kinds(&problems),
            [ProblemKind::Accessibility, ProblemKind::PenInjection]
        );
    }

    #[test]
    fn kinds_have_stable_ids_and_the_permissions_a_settings_pane() {
        for kind in ProblemKind::ALL {
            assert_eq!(ProblemKind::from_id(kind.id()), Some(kind));
        }
        assert_eq!(ProblemKind::from_id("nonsense"), None);
        assert!(
            ProblemKind::ScreenRecording
                .settings_url()
                .is_some_and(|u| u.ends_with("Privacy_ScreenCapture"))
        );
        assert!(
            ProblemKind::Accessibility
                .settings_url()
                .is_some_and(|u| u.ends_with("Privacy_Accessibility"))
        );
        assert_eq!(ProblemKind::ScreenCapture.settings_url(), None);
        assert!(ProblemKind::ScreenRecording.needs_restart());
        assert!(!ProblemKind::Accessibility.needs_restart());
    }
}

//! The computer's displays as the tablet sees them: which one is shown,
//! and the tablet as an extra screen. The logic is the same everywhere
//! (choosing, the two kinds of extra screen and their size steps, keeping
//! the extra screen a moment after a session for a reconnect); what differs
//! per OS sits behind [`DisplayBackend`]: listing the displays and making a
//! virtual one (`CGVirtualDisplay` on macOS, the Virtual Display Driver on
//! Windows, a GNOME virtual monitor on Linux).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use ib_capture::Display;
use ib_geometry::Region;

/// Name of the tablet's own display in the display list.
pub const EXTRA_NAME: &str = "This tablet (extra screen)";

/// How long the extra display outlives a session, so a tablet that
/// reconnects finds its windows where they were.
const EXTRA_GRACE: Duration = Duration::from_secs(15);

/// What the extra display is made for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExtraScreen {
    /// The tablet's drawing area in its pixels.
    pub viewport: (u32, u32),
    /// The part of it the display covers: all of it, or (`sharp`) as much
    /// as the tablet can show pixel for pixel.
    pub area: (u32, u32),
    /// The size of the picture the tablet is sent.
    pub picture: (u32, u32),
    /// Pixel for pixel on the tablet, with bars where the area is smaller
    /// than the drawing area; otherwise the picture is stretched to fill.
    pub sharp: bool,
    /// The size step, from larger text to more space (backends with
    /// [`DisplayBackend::size_steps`] > 1).
    pub step: usize,
}

/// A virtual display made for the tablet; it goes away when dropped.
pub trait VirtualScreen: Send {
    /// Its id in [`DisplayBackend::list`] (or the id it is listed under).
    fn id(&self) -> u64;

    /// Gives it a new shape or size; `Ok(false)` if it can't change and
    /// must be made again.
    fn reshape(&mut self, wanted: &ExtraScreen) -> anyhow::Result<bool>;

    /// The size to list it with, when the OS doesn't list it itself (the
    /// Linux virtual monitor is a stream of its own).
    fn own_listing(&self) -> Option<(u32, u32)> {
        None
    }

    /// Input that has to go through the virtual screen's own session
    /// (Linux), if any.
    fn input_sink(&self) -> Option<Box<dyn ib_inject::PenSink>> {
        None
    }

    /// Capture that has to go through the virtual screen's own session
    /// (Linux), if any; otherwise the OS's capture of its id is used.
    fn capture(&self) -> Option<Box<dyn ib_capture::ScreenSource>> {
        None
    }
}

/// What differs per OS.
pub trait DisplayBackend: Send + Sync {
    /// The displays, main first.
    fn list(&self) -> Vec<Display>;

    /// Whether a display other than the main one can be shown.
    fn can_choose(&self) -> bool;

    /// Whether the tablet can become an extra screen here.
    fn virtual_supported(&self) -> bool;

    /// How many size steps an extra screen has (1: the OS's own scaling).
    fn size_steps(&self) -> usize {
        1
    }

    fn create(&self, wanted: &ExtraScreen) -> anyhow::Result<Box<dyn VirtualScreen>>;
}

struct State {
    /// The display shown (its id), if not the main one.
    chosen: Option<u64>,
    extra: Option<(Box<dyn VirtualScreen>, ExtraScreen)>,
    extend_wanted: bool,
    sharp_wanted: bool,
    /// The size step chosen on the tablet; `None`: the kind's default.
    step_wanted: Option<usize>,
}

/// The displays and the extra screen of this host.
pub struct Displays {
    backend: Box<dyn DisplayBackend>,
    state: Mutex<State>,
    /// Counts sessions, so an old session's clean-up can't undo a newer one.
    sessions: AtomicU64,
    grace: Duration,
}

impl std::fmt::Debug for Displays {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Displays")
    }
}

static GLOBAL: OnceLock<Displays> = OnceLock::new();

impl Displays {
    /// This computer's displays (one per process: the OS's displays are).
    pub fn get() -> &'static Self {
        GLOBAL.get_or_init(|| Self::new(platform_backend(), EXTRA_GRACE))
    }

    pub fn new(backend: Box<dyn DisplayBackend>, grace: Duration) -> Self {
        Self {
            backend,
            state: Mutex::new(State {
                chosen: None,
                extra: None,
                extend_wanted: false,
                sharp_wanted: false,
                step_wanted: None,
            }),
            sessions: AtomicU64::new(0),
            grace,
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The displays the host could show, main display first; the extra
    /// screen under its own name.
    pub fn all(&self) -> Vec<Display> {
        let mut all = self.backend.list();
        let state = self.state();
        if let Some((extra, _)) = &state.extra {
            let id = extra.id();
            match extra.own_listing() {
                Some((width, height)) => all.push(Display {
                    id,
                    name: EXTRA_NAME.into(),
                    // A stream of its own: its bounds start at 0,0.
                    bounds: Region {
                        x: 0,
                        y: 0,
                        width,
                        height,
                    },
                    primary: false,
                }),
                None => {
                    for d in all.iter_mut().filter(|d| d.id == id) {
                        EXTRA_NAME.clone_into(&mut d.name);
                    }
                }
            }
        }
        all
    }

    /// The display shown, if not the main one.
    pub fn chosen(&self) -> Option<u64> {
        self.state().chosen
    }

    /// The display shown, if not the main one and still connected (it may
    /// have been unplugged since it was chosen).
    pub fn chosen_connected(&self) -> Option<Display> {
        let id = self.chosen()?;
        self.all().into_iter().find(|d| d.id == id)
    }

    /// Position in [`all`](Self::all) of the display shown.
    pub fn current(&self) -> usize {
        let chosen = self.chosen();
        self.all()
            .iter()
            .position(|d| Some(d.id) == chosen)
            .unwrap_or(0)
    }

    /// Makes the display at `index` of [`all`](Self::all) the one new
    /// captures and the pen use. The caller restarts capture and tells the
    /// pen thread.
    pub fn switch(&self, index: usize) -> anyhow::Result<Display> {
        let all = self.all();
        let Some(display) = all.get(index) else {
            anyhow::bail!(
                "there is no display {}. Connected displays:\n{}",
                index + 1,
                describe(&all)
            );
        };
        if !display.primary {
            anyhow::ensure!(
                self.backend.can_choose() || self.is_extra(display.id),
                "choosing a display works on macOS and Windows only so far"
            );
        }
        self.state().chosen = (!display.primary).then_some(display.id);
        Ok(display.clone())
    }

    /// One line per display for `--list-displays`.
    pub fn describe(&self) -> String {
        describe(&self.all())
    }

    pub fn is_extra(&self, id: u64) -> bool {
        self.state()
            .extra
            .as_ref()
            .is_some_and(|(e, _)| e.id() == id)
    }

    pub fn extend_supported(&self) -> bool {
        self.backend.virtual_supported()
    }

    /// Whether the tablet is an extra display right now.
    pub fn extending(&self) -> bool {
        self.state().extra.is_some()
    }

    pub fn extend_wanted(&self) -> bool {
        self.state().extend_wanted
    }

    /// `--extend`, or the tablet's choice in its display menu.
    pub fn set_extend_wanted(&self, wanted: bool) {
        self.state().extend_wanted = wanted;
    }

    pub fn sharp_wanted(&self) -> bool {
        self.state().sharp_wanted
    }

    pub fn set_sharp_wanted(&self, wanted: bool) {
        self.state().sharp_wanted = wanted;
    }

    pub fn size_steps(&self) -> usize {
        self.backend.size_steps().max(1)
    }

    /// The step a kind starts at: pixel for pixel for the sharp kind, a
    /// Mac's usual 1.5 for the one that fills the tablet.
    pub fn default_step(&self, sharp: bool) -> usize {
        if sharp || self.size_steps() < 3 { 0 } else { 2 }
    }

    /// The size step for the extra display of kind `sharp`.
    pub fn step_wanted(&self, sharp: bool) -> usize {
        let wanted = self.state().step_wanted;
        wanted.map_or_else(
            || self.default_step(sharp),
            |s| s.min(self.size_steps() - 1),
        )
    }

    /// The tablet chose a size step; `None` goes back to the kind's default.
    pub fn set_step_wanted(&self, step: Option<usize>) {
        self.state().step_wanted = step;
    }

    /// What the extra display was made for, while there is one.
    pub fn extra_screen(&self) -> Option<ExtraScreen> {
        self.state().extra.as_ref().map(|(_, made_for)| *made_for)
    }

    /// Input that must go through the extra screen's own session (Linux).
    pub fn extra_input_sink(&self) -> Option<Box<dyn ib_inject::PenSink>> {
        self.state()
            .extra
            .as_ref()
            .and_then(|(e, _)| e.input_sink())
    }

    /// Capture of the extra screen through its own session, when it is the
    /// display shown and needs that (Linux).
    pub fn extra_capture(&self) -> Option<Box<dyn ib_capture::ScreenSource>> {
        let state = self.state();
        let (extra, _) = state.extra.as_ref()?;
        if state.chosen != Some(extra.id()) {
            return None;
        }
        extra.capture()
    }

    /// Makes the tablet an extra display as `wanted` describes, or changes
    /// the existing one to that (rotated, another kind or size). Returns
    /// its position in [`all`](Self::all); the caller switches to it.
    pub fn extend(&self, wanted: ExtraScreen) -> anyhow::Result<usize> {
        let (width, height) = wanted.area;
        anyhow::ensure!(width > 0 && height > 0, "the tablet's size isn't known yet");
        anyhow::ensure!(
            self.backend.virtual_supported(),
            "using the tablet as an extra screen isn't available on this computer"
        );
        let id = {
            let mut state = self.state();
            // Another kind is another display to the system; a shape the
            // display can't take means a new one (the old goes first, so
            // its windows move back).
            let mut kept = false;
            if let Some((screen, made_for)) = state.extra.as_mut()
                && made_for.sharp == wanted.sharp
                && screen.reshape(&wanted)?
            {
                *made_for = wanted;
                kept = true;
            }
            if !kept {
                if let Some((old, _)) = state.extra.take()
                    && state.chosen == Some(old.id())
                {
                    state.chosen = None;
                }
                state.extra = Some((self.backend.create(&wanted)?, wanted));
            }
            state.extra.as_ref().map(|(e, _)| e.id())
        };
        // The OS adds the display, and changes its shape, a moment later.
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            let found = self.all().into_iter().position(|d| {
                Some(d.id) == id && (d.bounds.width >= d.bounds.height) == (width >= height)
            });
            if let Some(index) = found {
                return Ok(index);
            }
            if std::time::Instant::now() > deadline {
                self.stop_extending();
                anyhow::bail!("the extra display didn't appear");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Removes the extra display. Windows on it move to the other displays.
    pub fn stop_extending(&self) {
        let mut state = self.state();
        if let Some((gone, _)) = state.extra.take()
            && state.chosen == Some(gone.id())
        {
            state.chosen = None;
        }
    }

    /// A session begins. Returns the main display if the display that was
    /// shown is gone (unplugged, or the extra display was removed), so the
    /// caller shows that one instead.
    pub fn session_started(&self) -> Option<Display> {
        self.sessions.fetch_add(1, Ordering::SeqCst);
        let id = self.chosen()?;
        let all = self.all();
        if all.iter().any(|d| d.id == id) {
            return None;
        }
        self.state().chosen = None;
        all.into_iter().next()
    }

    /// A session ended: the extra display stays for a short while, then
    /// goes unless a session started in between.
    pub fn session_ended(&'static self) {
        if !self.extending() {
            return;
        }
        let session = self.sessions.load(Ordering::SeqCst);
        let grace = self.grace;
        let spawned = std::thread::Builder::new()
            .name("inkbridge-extra-display".into())
            .spawn(move || {
                std::thread::sleep(grace);
                if self.sessions.load(Ordering::SeqCst) == session {
                    tracing::info!("no tablet came back, removing the extra display");
                    self.stop_extending();
                }
            });
        if spawned.is_err() {
            self.stop_extending();
        }
    }
}

fn describe(all: &[Display]) -> String {
    let lines: Vec<String> = all
        .iter()
        .enumerate()
        .map(|(i, d)| {
            format!(
                "{}: {}, {}x{}{}",
                i + 1,
                d.name,
                d.bounds.width,
                d.bounds.height,
                if d.primary { " (main)" } else { "" }
            )
        })
        .collect();
    lines.join("\n")
}

/// The main display alone, for OSes that list no others.
#[cfg(not(target_os = "macos"))]
fn main_only() -> Vec<Display> {
    vec![Display {
        id: 0,
        name: "Main display".into(),
        bounds: crate::platform::primary_display(),
        primary: true,
    }]
}

fn platform_backend() -> Box<dyn DisplayBackend> {
    #[cfg(target_os = "macos")]
    {
        Box::new(mac::Backend)
    }
    #[cfg(windows)]
    {
        Box::new(windows::Backend)
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        Box::new(linux::Backend)
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use super::{Display, DisplayBackend, ExtraScreen, VirtualScreen};

    pub struct Backend;

    struct Screen(ib_capture::MacVirtualDisplay);

    impl VirtualScreen for Screen {
        fn id(&self) -> u64 {
            u64::from(self.0.id())
        }

        fn reshape(&mut self, wanted: &ExtraScreen) -> anyhow::Result<bool> {
            self.0.resize(wanted.area.0, wanted.area.1, wanted.step)?;
            Ok(true)
        }
    }

    impl DisplayBackend for Backend {
        fn list(&self) -> Vec<Display> {
            ib_capture::mac_displays()
        }

        fn can_choose(&self) -> bool {
            true
        }

        fn virtual_supported(&self) -> bool {
            ib_capture::MacVirtualDisplay::supported()
        }

        fn size_steps(&self) -> usize {
            ib_capture::SIZE_STEPS.len()
        }

        fn create(&self, wanted: &ExtraScreen) -> anyhow::Result<Box<dyn VirtualScreen>> {
            let (w, h) = wanted.area;
            Ok(Box::new(Screen(ib_capture::MacVirtualDisplay::new(
                "Inkbridge tablet",
                w,
                h,
                wanted.step,
                wanted.sharp,
            )?)))
        }
    }
}

#[cfg(windows)]
mod windows {
    use super::{Display, DisplayBackend, ExtraScreen, VirtualScreen};

    pub struct Backend;

    struct Screen(ib_capture::WindowsVirtualDisplay);

    impl VirtualScreen for Screen {
        fn id(&self) -> u64 {
            u64::from(self.0.id())
        }

        fn reshape(&mut self, wanted: &ExtraScreen) -> anyhow::Result<bool> {
            self.0
                .resize(wanted.area.0, wanted.area.1, wanted.picture)?;
            Ok(true)
        }
    }

    impl DisplayBackend for Backend {
        fn list(&self) -> Vec<Display> {
            match ib_capture::windows_displays() {
                Ok(all) if !all.is_empty() => all,
                Ok(_) => super::main_only(),
                Err(e) => {
                    tracing::warn!("could not list the displays: {e}");
                    super::main_only()
                }
            }
        }

        fn can_choose(&self) -> bool {
            true
        }

        fn virtual_supported(&self) -> bool {
            ib_capture::WindowsVirtualDisplay::supported()
        }

        fn create(&self, wanted: &ExtraScreen) -> anyhow::Result<Box<dyn VirtualScreen>> {
            let (w, h) = wanted.area;
            Ok(Box::new(Screen(ib_capture::WindowsVirtualDisplay::new(
                "Inkbridge tablet",
                w,
                h,
                wanted.picture,
                wanted.sharp,
            )?)))
        }
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod linux {
    use super::{Display, DisplayBackend, ExtraScreen, VirtualScreen};

    /// The main display only; on GNOME (Wayland) a virtual monitor as the
    /// extra screen.
    pub struct Backend;

    /// Its id in the display list (the main display is 0).
    #[cfg(all(target_os = "linux", feature = "wayland"))]
    const EXTRA_ID: u64 = 1;

    #[cfg(all(target_os = "linux", feature = "wayland"))]
    struct Screen(crate::wayland::ExtraMonitor);

    #[cfg(all(target_os = "linux", feature = "wayland"))]
    impl VirtualScreen for Screen {
        fn id(&self) -> u64 {
            EXTRA_ID
        }

        /// Another shape needs a new monitor.
        fn reshape(&mut self, wanted: &ExtraScreen) -> anyhow::Result<bool> {
            Ok(self.0.size() == wanted.area)
        }

        fn own_listing(&self) -> Option<(u32, u32)> {
            Some(self.0.size())
        }

        fn input_sink(&self) -> Option<Box<dyn ib_inject::PenSink>> {
            self.0.input_sink()
        }

        fn capture(&self) -> Option<Box<dyn ib_capture::ScreenSource>> {
            Some(self.0.capture())
        }
    }

    impl DisplayBackend for Backend {
        fn list(&self) -> Vec<Display> {
            super::main_only()
        }

        fn can_choose(&self) -> bool {
            false
        }

        fn virtual_supported(&self) -> bool {
            #[cfg(all(target_os = "linux", feature = "wayland"))]
            {
                crate::wayland::extra_screen_supported()
            }
            #[cfg(not(all(target_os = "linux", feature = "wayland")))]
            {
                false
            }
        }

        fn create(&self, wanted: &ExtraScreen) -> anyhow::Result<Box<dyn VirtualScreen>> {
            #[cfg(all(target_os = "linux", feature = "wayland"))]
            {
                let (w, h) = wanted.area;
                Ok(Box::new(Screen(crate::wayland::ExtraMonitor::new(w, h)?)))
            }
            #[cfg(not(all(target_os = "linux", feature = "wayland")))]
            {
                let _ = wanted;
                anyhow::bail!(
                    "using the tablet as an extra screen works on macOS, Windows and GNOME only so far"
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    /// Virtual displays the fake OS lists: id and size.
    type Live = Arc<Mutex<Vec<(u64, (u32, u32))>>>;

    /// One main display; virtual displays show up in the list at once, as
    /// the OS lists them (macOS, Windows).
    #[derive(Default)]
    struct Fake {
        made: Arc<AtomicUsize>,
        live: Live,
    }

    struct FakeScreen {
        id: u64,
        live: Live,
    }

    impl VirtualScreen for FakeScreen {
        fn id(&self) -> u64 {
            self.id
        }
        fn reshape(&mut self, wanted: &ExtraScreen) -> anyhow::Result<bool> {
            for d in self
                .live
                .lock()
                .unwrap()
                .iter_mut()
                .filter(|d| d.0 == self.id)
            {
                d.1 = wanted.area;
            }
            Ok(true)
        }
    }

    impl Drop for FakeScreen {
        fn drop(&mut self) {
            self.live.lock().unwrap().retain(|d| d.0 != self.id);
        }
    }

    impl DisplayBackend for Fake {
        fn list(&self) -> Vec<Display> {
            let main = Display {
                id: 1,
                name: "Main".into(),
                bounds: Region {
                    x: 0,
                    y: 0,
                    width: 3000,
                    height: 2000,
                },
                primary: true,
            };
            let mut all = vec![main];
            for &(id, (width, height)) in self.live.lock().unwrap().iter() {
                all.push(Display {
                    id,
                    name: "Virtual".into(),
                    bounds: Region {
                        x: 0,
                        y: 0,
                        width,
                        height,
                    },
                    primary: false,
                });
            }
            all
        }
        fn can_choose(&self) -> bool {
            true
        }
        fn virtual_supported(&self) -> bool {
            true
        }
        fn size_steps(&self) -> usize {
            6
        }
        fn create(&self, wanted: &ExtraScreen) -> anyhow::Result<Box<dyn VirtualScreen>> {
            let id = 100 + self.made.fetch_add(1, Ordering::SeqCst) as u64;
            self.live.lock().unwrap().push((id, wanted.area));
            Ok(Box::new(FakeScreen {
                id,
                live: self.live.clone(),
            }))
        }
    }

    fn wanted(area: (u32, u32), sharp: bool) -> ExtraScreen {
        ExtraScreen {
            viewport: area,
            area,
            picture: area,
            sharp,
            step: 0,
        }
    }

    fn displays(grace: Duration) -> (&'static Displays, Arc<AtomicUsize>) {
        let fake = Fake::default();
        let made = fake.made.clone();
        (
            Box::leak(Box::new(Displays::new(Box::new(fake), grace))),
            made,
        )
    }

    #[test]
    fn the_extra_screen_is_listed_under_its_name_and_reshaped_in_place() {
        let (d, made) = displays(Duration::from_secs(60));
        let index = d.extend(wanted((1920, 1200), false)).unwrap();
        let shown = d.switch(index).unwrap();
        assert_eq!(shown.name, EXTRA_NAME);
        // Rotated: the same display takes the new shape.
        let index = d.extend(wanted((1200, 1920), false)).unwrap();
        assert_eq!(d.all()[index].bounds.height, 1920);
        assert_eq!(made.load(Ordering::SeqCst), 1);
        // The other kind is a new display; the old one is no longer shown.
        d.extend(wanted((1920, 1088), true)).unwrap();
        assert_eq!(made.load(Ordering::SeqCst), 2);
        assert_eq!(d.chosen(), None);
    }

    #[test]
    fn a_session_starting_within_the_grace_keeps_the_extra_screen() {
        let (d, _) = displays(Duration::from_millis(100));
        d.extend(wanted((1920, 1200), false)).unwrap();
        d.session_started();
        d.session_ended();
        d.session_started(); // the tablet came back
        std::thread::sleep(Duration::from_millis(250));
        assert!(d.extending());
        d.session_ended();
        std::thread::sleep(Duration::from_millis(250));
        assert!(!d.extending(), "nobody came back");
    }

    #[test]
    fn a_shown_display_that_is_gone_falls_back_to_the_main_one() {
        let (d, _) = displays(Duration::from_secs(60));
        let index = d.extend(wanted((1920, 1200), false)).unwrap();
        d.switch(index).unwrap();
        d.stop_extending();
        assert_eq!(d.chosen(), None);
        assert!(
            d.session_started().is_none(),
            "nothing chosen: nothing to fall back from"
        );
    }

    #[test]
    fn an_unplugged_shown_display_is_not_connected() {
        let fake = Fake::default();
        let live = fake.live.clone();
        let d = Box::leak(Box::new(Displays::new(
            Box::new(fake),
            Duration::from_secs(60),
        )));
        let index = d.extend(wanted((1920, 1200), false)).unwrap();
        let shown = d.switch(index).unwrap();
        assert_eq!(d.chosen_connected().map(|c| c.id), Some(shown.id));
        // Gone from the OS's list without the host removing it.
        live.lock().unwrap().clear();
        assert_eq!(d.chosen(), Some(shown.id));
        assert!(d.chosen_connected().is_none());
    }

    #[test]
    fn size_steps_start_per_kind_and_stay_in_range() {
        let (d, _) = displays(Duration::from_secs(60));
        assert_eq!((d.step_wanted(true), d.step_wanted(false)), (0, 2));
        d.set_step_wanted(Some(99));
        assert_eq!(d.step_wanted(false), 5);
        d.set_step_wanted(None);
        assert_eq!(d.step_wanted(false), 2);
    }
}

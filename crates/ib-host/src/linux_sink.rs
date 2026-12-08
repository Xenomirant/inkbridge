//! Linux Wayland: pen, touch and keyboard follow the display the tablet
//! shows. On the main display they go to the main backend (the uinput
//! virtual devices, or the portal session of the main screen). On the
//! extra screens (virtual monitors, one per tablet, each with its own portal
//! session):
//! - with uinput, pen and touch go to a second set of uinput devices with
//!   product ids of their own. GNOME maps that set onto the virtual monitor
//!   and the main set onto the primary monitor, once when the extra screen
//!   is shown, so the pen keeps its pressure and moving it between the
//!   displays (two tablets taking turns) needs no new mapping. The host
//!   makes one extra screen on Linux so far, so there is one such set. The
//!   place of each extra screen ([`DisplayRoute::extra_screen`]) is there
//!   to pick a set per screen;
//! - without, the pen, touch and keys go to that screen's portal session. Its
//!   absolute positions are refused by xdg-desktop-portal up to at least
//!   1.21 for virtual streams (they have no size; flatpak/xdg-desktop-portal
//!   #2077, fix in #2078), so only taps and keys work there until then.
//!
//! The session showing a display says what it is ([`PenSink::describe_display`]),
//! so nothing here waits for the display model, a process or the desktop
//! when the pen moves.

use std::sync::mpsc::{Sender, channel};
use std::thread::JoinHandle;

use ib_geometry::{DesktopPoint, Region};
use ib_inject::{DisplayRoute, InjectError, KeySink, PenSink, PointerSink, TouchPoint};
use ib_protocol::{Key, Modifiers, PenFeatures, PenSample};

/// Makes the extra screen's uinput devices.
pub type MakeDevices = Box<dyn FnOnce() -> Result<Box<dyn PenSink>, InjectError> + Send>;

/// Points the desktop's mapping of the uinput devices at monitors.
pub trait Mapper: Send {
    /// The extra screen was shown (made, or made again): the main devices
    /// go onto the primary monitor, the extra screen's onto it. Returns at
    /// once: it runs on the pen thread, and the work is done elsewhere.
    fn extra_screen_shown(&mut self);
}

/// With the uinput option: how the extra screen's devices are made (on
/// its first use) and mapped.
pub struct Uinput {
    pub make_extra: MakeDevices,
    pub mapper: Box<dyn Mapper>,
}

impl std::fmt::Debug for Uinput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Uinput").finish_non_exhaustive()
    }
}

/// An extra screen, as the session showing it described it.
struct ExtraScreen {
    id: u64,
    /// Its place among the host's extra screens.
    place: usize,
    /// Its own portal input session, if it has one.
    own: Option<Box<dyn PenSink>>,
}

pub struct DisplaySink {
    main: Box<dyn PenSink>,
    /// The extra screens described so far, at most one per place.
    extras: Vec<ExtraScreen>,
    /// The display the pen is on.
    current: Option<u64>,
    /// The main backend is the uinput pen (pressure, mapped by the desktop).
    uinput: Option<UinputState>,
}

struct UinputState {
    make_extra: Option<MakeDevices>,
    mapper: Box<dyn Mapper>,
    /// The extra screen's devices, once made.
    extra_devices: Option<Box<dyn PenSink>>,
}

impl std::fmt::Debug for DisplaySink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DisplaySink")
            .field("main", &self.main.name())
            .field(
                "extras",
                &self.extras.iter().map(|e| e.id).collect::<Vec<_>>(),
            )
            .field("current", &self.current)
            .field("uinput", &self.uinput.is_some())
            .finish_non_exhaustive()
    }
}

impl DisplaySink {
    /// `uinput`: given when `main` is the uinput devices.
    pub fn new(main: Box<dyn PenSink>, uinput: Option<Uinput>) -> Self {
        Self {
            main,
            extras: Vec::new(),
            current: None,
            uinput: uinput.map(|u| UinputState {
                make_extra: Some(u.make_extra),
                mapper: u.mapper,
                extra_devices: None,
            }),
        }
    }

    fn on_extra(&self) -> bool {
        self.current
            .is_some_and(|c| self.extras.iter().any(|e| e.id == c))
    }

    /// Where the pen and fingers go: the devices mapped to the display the
    /// pen is on.
    fn pen(&mut self) -> &mut Box<dyn PenSink> {
        let Self {
            main,
            extras,
            current,
            uinput,
        } = self;
        let Some(shown) = extras.iter_mut().find(|e| Some(e.id) == *current) else {
            return main;
        };
        let own = match uinput {
            Some(u) => u.extra_devices.as_mut(),
            None => shown.own.as_mut(),
        };
        own.unwrap_or(main)
    }

    /// Where scrolling and keys go: the uinput devices are not tied to a
    /// monitor for these, so always the main ones.
    fn others(&mut self) -> &mut Box<dyn PenSink> {
        if self.uinput.is_some() {
            &mut self.main
        } else {
            self.pen()
        }
    }
}

impl PenSink for DisplaySink {
    fn name(&self) -> &'static str {
        self.main.name()
    }

    fn features(&self) -> PenFeatures {
        self.main.features()
    }

    fn emit(&mut self, sample: &PenSample, at: DesktopPoint) -> Result<(), InjectError> {
        self.pen().emit(sample, at)
    }

    fn describe_display(&mut self, id: u64, route: DisplayRoute) {
        // What was described under this id, or at this place, is gone or
        // was renumbered: another tablet's extra screen stays.
        let (gone, kept) = std::mem::take(&mut self.extras)
            .into_iter()
            .partition(|e| e.id == id || Some(e.place) == route.extra_screen);
        self.extras = kept;
        for mut old in gone.into_iter().filter_map(|e: ExtraScreen| e.own) {
            let _ = old.release();
        }
        if let Some(place) = route.extra_screen {
            tracing::info!(
                place,
                extra_session = route.own_input.is_some(),
                pressure_pen = self.uinput.is_some(),
                "input follows the extra screen"
            );
            self.extras.push(ExtraScreen {
                id,
                place,
                own: route.own_input,
            });
            if let Some(u) = &mut self.uinput {
                if let Some(make) = u.make_extra.take() {
                    match make() {
                        Ok(devices) => u.extra_devices = Some(devices),
                        Err(e) => tracing::warn!(
                            "no pen devices for the extra screen, the pen stays on the main \
                             display: {e}"
                        ),
                    }
                }
                u.mapper.extra_screen_shown();
            }
        }
    }

    fn set_display(&mut self, id: u64, bounds: Region) {
        self.current = Some(id);
        let on_extra = self.on_extra();
        if on_extra
            && let Some(devices) = self.uinput.as_mut().and_then(|u| u.extra_devices.as_mut())
        {
            devices.set_display(id, bounds);
        }
        self.main.set_display(id, bounds);
    }

    fn release(&mut self) -> Result<(), InjectError> {
        for own in self.extras.iter_mut().filter_map(|e| e.own.as_mut()) {
            let _ = own.release();
        }
        if let Some(devices) = self.uinput.as_mut().and_then(|u| u.extra_devices.as_mut()) {
            let _ = devices.release();
        }
        self.main.release()
    }

    fn pointer(&mut self) -> Option<&mut dyn PointerSink> {
        Some(self)
    }

    fn keys(&mut self) -> Option<&mut dyn KeySink> {
        if self.main.keys().is_some() {
            Some(self)
        } else {
            None
        }
    }
}

impl PointerSink for DisplaySink {
    fn native_touch(&mut self) -> bool {
        self.pen().pointer().is_some_and(PointerSink::native_touch)
    }

    fn touch(&mut self, frame: &[TouchPoint]) -> Result<(), InjectError> {
        self.pen()
            .pointer()
            .ok_or_else(|| InjectError::unsupported("touch"))?
            .touch(frame)
    }

    fn scroll(&mut self, dx_px: f64, dy_px: f64) -> Result<(), InjectError> {
        self.others()
            .pointer()
            .ok_or_else(|| InjectError::unsupported("scrolling"))?
            .scroll(dx_px, dy_px)
    }

    fn scroll_end(&mut self) -> Result<(), InjectError> {
        self.others()
            .pointer()
            .map_or(Ok(()), PointerSink::scroll_end)
    }

    fn move_pointer(&mut self, at: DesktopPoint) -> Result<(), InjectError> {
        self.pen().pointer().map_or(Ok(()), |p| p.move_pointer(at))
    }
}

impl KeySink for DisplaySink {
    fn type_text(&mut self, text: &str) -> Result<(), InjectError> {
        self.others()
            .keys()
            .ok_or_else(|| InjectError::unsupported("typing"))?
            .type_text(text)
    }

    fn key(&mut self, key: Key, modifiers: Modifiers) -> Result<(), InjectError> {
        self.others()
            .keys()
            .ok_or_else(|| InjectError::unsupported("keys"))?
            .key(key, modifiers)
    }
}

/// A thread that runs a job when asked, off the pen thread. Requests that
/// come while the job runs make one more run, not one each. Dropping it
/// waits for a run still going.
#[derive(Debug)]
pub struct Worker {
    tx: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    /// Starts the thread `name` for `job`; `None` if the OS refuses.
    pub fn start(name: &str, mut job: impl FnMut() + Send + 'static) -> Option<Self> {
        let (tx, rx) = channel::<()>();
        let thread = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                while rx.recv().is_ok() {
                    while rx.try_recv().is_ok() {}
                    job();
                }
            })
            .map_err(|e| tracing::warn!("could not start {name}: {e}"))
            .ok()?;
        Some(Self {
            tx: Some(tx),
            thread: Some(thread),
        })
    }

    /// Asks for one more run. Never waits.
    pub fn request(&self) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(());
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        drop(self.tx.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// [`Mapper`] for GNOME: `gdbus` and `gsettings` run on a worker thread.
/// Resets the mapping of all our devices when dropped (the host exits).
#[derive(Debug, Default)]
pub struct GnomeMapper {
    worker: Option<Worker>,
}

impl Mapper for GnomeMapper {
    fn extra_screen_shown(&mut self) {
        if self.worker.is_none() {
            self.worker = Worker::start("inkbridge-gnome-map", gnome::map_for_extra_screen);
        }
        if let Some(w) = &self.worker {
            w.request();
        } else {
            tracing::warn!("the pen devices are not mapped to the extra screen");
        }
    }
}

impl Drop for GnomeMapper {
    fn drop(&mut self) {
        // A mapping still running goes first, so the reset stays.
        drop(self.worker.take());
        gnome::reset_all();
    }
}

/// GNOME's per-device mapping of pen tablets and touchscreens
/// (`org.gnome.desktop.peripherals.tablet` / `.touchscreen`, keyed by
/// vendor:product): which monitor a device covers. Set with the `gsettings`
/// tool; the monitors come from Mutter's display config.
pub mod gnome {
    /// One monitor: its connector and the [vendor, product, serial] GNOME
    /// identifies it by.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Monitor {
        pub primary: bool,
        pub connector: String,
        pub spec: [String; 3],
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Target {
        /// The virtual monitor of the extra screen.
        Virtual,
        /// The primary monitor.
        Primary,
    }

    /// The uinput devices with a monitor mapping.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Device {
        Pen,
        Touch,
        /// The extra screen's own pen and touchscreen.
        ExtraPen,
        ExtraTouch,
    }

    const ALL: [Device; 4] = [
        Device::Pen,
        Device::Touch,
        Device::ExtraPen,
        Device::ExtraTouch,
    ];

    fn settings_path(device: Device) -> String {
        use ib_inject::uinput_ids;
        let (schema, group, product) = match device {
            Device::Pen => ("tablet", "tablets", uinput_ids::PEN),
            Device::Touch => ("touchscreen", "touchscreens", uinput_ids::TOUCH),
            Device::ExtraPen => ("tablet", "tablets", uinput_ids::EXTRA_PEN),
            Device::ExtraTouch => ("touchscreen", "touchscreens", uinput_ids::EXTRA_TOUCH),
        };
        format!(
            "org.gnome.desktop.peripherals.{schema}:/org/gnome/desktop/peripherals/{group}/{:04x}:{product:04x}/",
            uinput_ids::VENDOR
        )
    }

    /// Maps the main devices onto the primary monitor and the extra
    /// screen's onto the virtual monitor (with it there, "automatic" could
    /// pick either). Slow (it runs `gdbus` once and `gsettings` per
    /// device): never on the pen thread.
    pub fn map_for_extra_screen() {
        let monitors = current_monitors();
        for (device, target) in [
            (Device::Pen, Target::Primary),
            (Device::Touch, Target::Primary),
            (Device::ExtraPen, Target::Virtual),
            (Device::ExtraTouch, Target::Virtual),
        ] {
            map(&monitors, device, target);
        }
    }

    /// Maps a uinput device onto `target` among `monitors`; logs and
    /// carries on if it can't.
    fn map(monitors: &[Monitor], device: Device, target: Target) {
        let chosen = monitors.iter().find(|m| match target {
            Target::Virtual => m.connector.starts_with("Meta-"),
            Target::Primary => m.primary,
        });
        let Some(m) = chosen else {
            tracing::warn!(?device, ?target, ?monitors, "no monitor to map to");
            return;
        };
        let value = format!(
            "[{}]",
            m.spec
                .iter()
                .map(|s| format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'")))
                .collect::<Vec<_>>()
                .join(", ")
        );
        match crate::process::command("gsettings")
            .args(["set", &settings_path(device), "output", &value])
            .status()
        {
            Ok(s) if s.success() => tracing::info!(?device, connector = %m.connector, "mapped"),
            other => tracing::warn!(?device, ?other, "could not map to {}", m.connector),
        }
    }

    /// All our devices back to GNOME's automatic mapping.
    pub fn reset_all() {
        for device in ALL {
            let _ = crate::process::command("gsettings")
                .args(["reset", &settings_path(device), "output"])
                .status();
        }
    }

    fn current_monitors() -> Vec<Monitor> {
        let out = crate::process::command("gdbus")
            .args([
                "call",
                "--session",
                "--dest",
                "org.gnome.Mutter.DisplayConfig",
                "--object-path",
                "/org/gnome/Mutter/DisplayConfig",
                "--method",
                "org.gnome.Mutter.DisplayConfig.GetCurrentState",
            ])
            .output();
        match out {
            Ok(o) if o.status.success() => {
                parse_logical_monitors(&String::from_utf8_lossy(&o.stdout))
            }
            _ => Vec::new(),
        }
    }

    /// The monitors of `GetCurrentState`'s logical monitors, from gdbus's
    /// text output: `(x, y, scale, uint32 t, primary, [('conn', 'vendor',
    /// 'product', 'serial')], {...})`.
    pub fn parse_logical_monitors(text: &str) -> Vec<Monitor> {
        let mut found = Vec::new();
        let mut rest = text;
        while let Some(i) = rest.find(", [(") {
            let before = rest[..i].trim_end();
            let primary = if before.ends_with("true") {
                Some(true)
            } else if before.ends_with("false") {
                Some(false)
            } else {
                None
            };
            rest = &rest[i + 4..];
            if let Some(primary) = primary
                && let Some(strings) = quoted_strings::<4>(rest)
            {
                let [connector, vendor, product, serial] = strings;
                found.push(Monitor {
                    primary,
                    connector,
                    spec: [vendor, product, serial],
                });
            }
        }
        found
    }

    /// The first `N` quoted strings of `s` (separated by ", ").
    fn quoted_strings<const N: usize>(s: &str) -> Option<[String; N]> {
        let mut out: [String; N] = std::array::from_fn(|_| String::new());
        let mut chars = s.chars().peekable();
        for slot in &mut out {
            while chars.peek().is_some_and(|c| *c == ',' || *c == ' ') {
                chars.next();
            }
            let quote = chars.next().filter(|c| *c == '\'' || *c == '"')?;
            loop {
                match chars.next()? {
                    '\\' => slot.push(chars.next()?),
                    c if c == quote => break,
                    c => slot.push(c),
                }
            }
        }
        Some(out)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn finds_the_logical_monitors() {
            let text = "(uint32 9, [(('DP-6', 'AOC', 'Q27P10', 'AH1'), [('2560x1440@59.951', 2560, \
                1440, 59.95, 1.0, [1.0], {'is-current': <true>})], @a{sv} {})], [(0, 0, 1.0, \
                uint32 0, true, [('DP-6', 'AOC', 'Q27P10', 'AH1')], @a{sv} {}), (2560, 0, 1.0, \
                uint32 0, false, [('Meta-0', 'MetaVendor', \"Virtual remote monitor's\", '0x1')], \
                @a{sv} {})], {})";
            assert_eq!(
                parse_logical_monitors(text),
                vec![
                    Monitor {
                        primary: true,
                        connector: "DP-6".into(),
                        spec: ["AOC".into(), "Q27P10".into(), "AH1".into()],
                    },
                    Monitor {
                        primary: false,
                        connector: "Meta-0".into(),
                        spec: [
                            "MetaVendor".into(),
                            "Virtual remote monitor's".into(),
                            "0x1".into()
                        ],
                    },
                ]
            );
        }

        #[test]
        fn the_settings_path_uses_our_device_ids() {
            assert!(
                settings_path(Device::Pen)
                    .ends_with(".tablet:/org/gnome/desktop/peripherals/tablets/494b:0001/")
            );
            assert!(
                settings_path(Device::Touch).ends_with(
                    ".touchscreen:/org/gnome/desktop/peripherals/touchscreens/494b:0002/"
                )
            );
            assert!(
                settings_path(Device::ExtraPen)
                    .ends_with(".tablet:/org/gnome/desktop/peripherals/tablets/494b:0005/")
            );
            assert!(
                settings_path(Device::ExtraTouch).ends_with(
                    ".touchscreen:/org/gnome/desktop/peripherals/touchscreens/494b:0006/"
                )
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ib_inject::FakePenSink;
    use ib_protocol::{PenState, TouchPhase};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    /// A fake whose recordings the test keeps.
    struct Shared(Arc<Mutex<FakePenSink>>);

    impl PenSink for Shared {
        fn name(&self) -> &'static str {
            "shared-fake"
        }

        fn features(&self) -> PenFeatures {
            self.0.lock().unwrap().features()
        }

        fn emit(&mut self, s: &PenSample, at: DesktopPoint) -> Result<(), InjectError> {
            self.0.lock().unwrap().emit(s, at)
        }

        fn set_display(&mut self, id: u64, bounds: Region) {
            self.0.lock().unwrap().set_display(id, bounds);
        }

        fn release(&mut self) -> Result<(), InjectError> {
            self.0.lock().unwrap().release()
        }

        fn pointer(&mut self) -> Option<&mut dyn PointerSink> {
            Some(self)
        }

        fn keys(&mut self) -> Option<&mut dyn KeySink> {
            Some(self)
        }
    }

    impl PointerSink for Shared {
        fn scroll(&mut self, dx: f64, dy: f64) -> Result<(), InjectError> {
            self.0.lock().unwrap().scroll(dx, dy)
        }

        fn touch(&mut self, frame: &[TouchPoint]) -> Result<(), InjectError> {
            self.0.lock().unwrap().touch(frame)
        }
    }

    impl KeySink for Shared {
        fn type_text(&mut self, text: &str) -> Result<(), InjectError> {
            self.0.lock().unwrap().type_text(text)
        }

        fn key(&mut self, key: Key, modifiers: Modifiers) -> Result<(), InjectError> {
            self.0.lock().unwrap().key(key, modifiers)
        }
    }

    fn fake() -> Arc<Mutex<FakePenSink>> {
        Arc::new(Mutex::new(FakePenSink::default()))
    }

    const BOUNDS: Region = Region {
        x: 0,
        y: 0,
        width: 100,
        height: 100,
    };

    fn sample(state: PenState) -> PenSample {
        PenSample {
            state,
            ..PenSample::default()
        }
    }

    const AT: DesktopPoint = DesktopPoint { x: 1.0, y: 1.0 };

    fn finger() -> [TouchPoint; 1] {
        [TouchPoint {
            id: 0,
            at: AT,
            phase: TouchPhase::Down,
        }]
    }

    struct NoMapping;

    impl Mapper for NoMapping {
        fn extra_screen_shown(&mut self) {}
    }

    /// With uinput: pen and fingers go to the devices of the display the pen
    /// is on, keys and scrolling to the main devices.
    #[test]
    fn uinput_pen_and_fingers_follow_the_display() {
        let (main, extra) = (fake(), fake());
        let devices = extra.clone();
        let mut sink = DisplaySink::new(
            Box::new(Shared(main.clone())),
            Some(Uinput {
                make_extra: Box::new(move || Ok(Box::new(Shared(devices)) as Box<dyn PenSink>)),
                mapper: Box::new(NoMapping),
            }),
        );
        sink.describe_display(
            7,
            DisplayRoute {
                extra_screen: Some(0),
                own_input: None,
            },
        );
        sink.set_display(7, BOUNDS);
        sink.emit(&sample(PenState::Contact), AT).unwrap();
        sink.touch(&finger()).unwrap();
        sink.scroll(0.0, 1.0).unwrap();
        sink.key(Key::Enter, Modifiers::default()).unwrap();
        {
            let (main, extra) = (main.lock().unwrap(), extra.lock().unwrap());
            assert_eq!((extra.events.len(), extra.touch_frames.len()), (1, 1));
            assert_eq!((main.scrolls.len(), main.keys.len()), (1, 1));
            assert!(main.events.is_empty() && main.touch_frames.is_empty());
        }
        sink.set_display(1, BOUNDS);
        sink.emit(&sample(PenState::Contact), AT).unwrap();
        assert_eq!(main.lock().unwrap().events.len(), 1);
        // The id is no longer the extra screen (it went, and came back as
        // something else): the main devices.
        sink.describe_display(7, DisplayRoute::default());
        sink.set_display(7, BOUNDS);
        sink.emit(&sample(PenState::Contact), AT).unwrap();
        assert_eq!(main.lock().unwrap().events.len(), 2);
        assert_eq!(extra.lock().unwrap().events.len(), 1);
    }

    /// Without uinput: on the extra screen everything goes through its own
    /// portal session, which the session showing it handed over.
    #[test]
    fn without_uinput_the_extra_screen_uses_its_own_session() {
        let (main, own) = (fake(), fake());
        let mut sink = DisplaySink::new(Box::new(Shared(main.clone())), None);
        sink.describe_display(
            7,
            DisplayRoute {
                extra_screen: Some(0),
                own_input: Some(Box::new(Shared(own.clone()))),
            },
        );
        sink.set_display(1, BOUNDS);
        sink.emit(&sample(PenState::Hover), AT).unwrap();
        sink.set_display(7, BOUNDS);
        sink.emit(&sample(PenState::Hover), AT).unwrap();
        sink.key(Key::Enter, Modifiers::default()).unwrap();
        let (main, own) = (main.lock().unwrap(), own.lock().unwrap());
        assert_eq!((main.events.len(), main.keys.len()), (1, 0));
        assert_eq!((own.events.len(), own.keys.len()), (1, 1));
    }

    /// Two tablets' extra screens, each with its own portal session: the
    /// pen goes to the session of the screen it is on, and describing one
    /// screen leaves the other alone. A new screen at a place replaces the
    /// one described there before.
    #[test]
    fn each_extra_screen_keeps_its_own_session() {
        let (main, seven, eight, nine) = (fake(), fake(), fake(), fake());
        let mut sink = DisplaySink::new(Box::new(Shared(main.clone())), None);
        let route = |place, own: &Arc<Mutex<FakePenSink>>| DisplayRoute {
            extra_screen: Some(place),
            own_input: Some(Box::new(Shared(own.clone()))),
        };
        sink.describe_display(7, route(0, &seven));
        sink.describe_display(8, route(1, &eight));
        for id in [7, 8, 1] {
            sink.set_display(id, BOUNDS);
            sink.emit(&sample(PenState::Hover), AT).unwrap();
        }
        let events = |f: &Arc<Mutex<FakePenSink>>| f.lock().unwrap().events.len();
        assert_eq!((events(&seven), events(&eight), events(&main)), (1, 1, 1));

        // Place 0 has a new screen: 7 is gone and its session released.
        sink.describe_display(9, route(0, &nine));
        assert_eq!(seven.lock().unwrap().releases, 1);
        for id in [7, 8, 9] {
            sink.set_display(id, BOUNDS);
            sink.emit(&sample(PenState::Hover), AT).unwrap();
        }
        assert_eq!(
            (events(&seven), events(&eight), events(&nine), events(&main)),
            (1, 2, 1, 2)
        );
    }

    /// The mapping runs on its own thread: asking never waits for it, and
    /// requests that come while it runs make one more run.
    #[test]
    fn asking_for_a_slow_mapping_does_not_wait() {
        let runs = Arc::new(AtomicUsize::new(0));
        let worker = Worker::start("test-mapping", {
            let runs = runs.clone();
            move || {
                std::thread::sleep(Duration::from_millis(200));
                runs.fetch_add(1, Ordering::SeqCst);
            }
        })
        .unwrap();
        let started = Instant::now();
        for _ in 0..5 {
            worker.request();
        }
        assert!(started.elapsed() < Duration::from_millis(100));
        drop(worker);
        assert!((1..=2).contains(&runs.load(Ordering::SeqCst)));
    }
}

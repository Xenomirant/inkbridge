//! Linux Wayland: pen, touch and keyboard follow the display the tablet
//! shows. On the main display they go to the main backend (the uinput
//! virtual devices, or the portal session of the main screen). On the
//! extra screens (virtual monitors, one per tablet, each with its own portal
//! session):
//! - with uinput, pen and touch go to a pen and touchscreen of that screen,
//!   with product ids of their own per place
//!   ([`ib_inject::uinput_ids::extra_pair`]). They are made when a screen
//!   at that place is first shown, kept for the next screen there, and
//!   freed once the sink learns that no screen is there any more. GNOME
//!   maps each set onto its virtual monitor and the main set onto the
//!   primary monitor, once when a screen is shown and off the pen thread,
//!   so the pen keeps its pressure and moving it between the displays (two
//!   tablets taking turns) needs no new mapping;
//! - without, the pen, touch and keys go to that screen's portal session. Its
//!   absolute positions are refused by xdg-desktop-portal up to at least
//!   1.21 for virtual streams (they have no size; flatpak/xdg-desktop-portal
//!   #2077, fix in #2078), so only taps and keys work there until then.
//!
//! The session showing a display says what it is ([`PenSink::describe_display`]),
//! so nothing here waits for the display model, a process or the desktop
//! when the pen moves.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, Weak};
use std::thread::JoinHandle;

use ib_geometry::{DesktopPoint, Region};
use ib_inject::{DisplayRoute, InjectError, KeySink, PenSink, PointerSink, TouchPoint};
use ib_protocol::{Key, Modifiers, PenFeatures, PenSample};

/// Makes the uinput devices of the extra screen at a place.
pub type MakeDevices = Box<dyn FnMut(usize) -> Result<Box<dyn PenSink>, InjectError> + Send>;

/// Points the desktop's mapping of the uinput devices at monitors.
pub trait Mapper: Send {
    /// An extra screen was shown (made, or made again): the main devices go
    /// onto the primary monitor, and the devices of each place in `places`
    /// (those that exist now) onto that place's monitor. A place left out
    /// is gone and is not mapped again. Returns at once: it runs on the pen
    /// thread, and the work is done elsewhere.
    fn extra_screen_shown(&mut self, places: &BTreeSet<usize>);
}

/// With the uinput option: how the extra screens' devices are made (when a
/// screen at a place is first shown) and mapped.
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
    /// Upgrades while the screen exists (`None`: until described otherwise).
    alive: Option<Weak<()>>,
}

impl ExtraScreen {
    fn gone(&self) -> bool {
        self.alive.as_ref().is_some_and(|a| a.strong_count() == 0)
    }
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
    make_extra: MakeDevices,
    mapper: Box<dyn Mapper>,
    /// The devices of each place with an extra screen. `None`: they could
    /// not be made, and the pen stays on the main devices there.
    devices: BTreeMap<usize, Option<Box<dyn PenSink>>>,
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
            .field(
                "uinput_places",
                &self
                    .uinput
                    .as_ref()
                    .map(|u| u.devices.keys().copied().collect::<Vec<_>>()),
            )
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
                make_extra: u.make_extra,
                mapper: u.mapper,
                devices: BTreeMap::new(),
            }),
        }
    }

    /// The places whose uinput devices exist.
    pub fn device_places(&self) -> BTreeSet<usize> {
        self.uinput.as_ref().map_or_else(BTreeSet::new, |u| {
            u.devices
                .iter()
                .filter(|(_, d)| d.is_some())
                .map(|(p, _)| *p)
                .collect()
        })
    }

    /// The place of the extra screen the pen is on, if it is on one.
    fn current_place(&self) -> Option<usize> {
        let current = self.current?;
        self.extras
            .iter()
            .find(|e| e.id == current)
            .map(|e| e.place)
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
            Some(u) => u.devices.get_mut(&shown.place).and_then(Option::as_mut),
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

    /// Frees the uinput devices of places with no extra screen left.
    fn free_unused_devices(&mut self) {
        let Some(u) = &mut self.uinput else { return };
        let extras = &self.extras;
        u.devices.retain(|place, devices| {
            let used = extras.iter().any(|e| e.place == *place);
            if !used {
                if let Some(d) = devices {
                    let _ = d.release();
                }
                tracing::info!(place, "pen devices of the extra screen freed");
            }
            used
        });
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
        // was renumbered, as is a screen the host no longer has: another
        // tablet's extra screen stays.
        let (gone, kept): (Vec<ExtraScreen>, Vec<ExtraScreen>) = std::mem::take(&mut self.extras)
            .into_iter()
            .partition(|e| e.id == id || Some(e.place) == route.extra_screen || e.gone());
        self.extras = kept;
        for old in gone {
            if let Some(mut own) = old.own {
                let _ = own.release();
            }
            // Described again as it was: its devices go on as they are.
            if old.id == id && Some(old.place) == route.extra_screen {
                continue;
            }
            // Another screen at that place keeps its devices, out of range.
            if let Some(Some(d)) = self
                .uinput
                .as_mut()
                .and_then(|u| u.devices.get_mut(&old.place))
            {
                let _ = d.release();
            }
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
                alive: route.alive,
            });
            if let Some(u) = &mut self.uinput
                && !u.devices.contains_key(&place)
            {
                let made = (u.make_extra)(place)
                    .map_err(|e| {
                        tracing::warn!(
                            place,
                            "no pen devices for the extra screen, the pen stays on the main \
                             display's: {e}"
                        );
                    })
                    .ok();
                u.devices.insert(place, made);
            }
        }
        self.free_unused_devices();
        if route.extra_screen.is_some() {
            let places = self.device_places();
            if let Some(u) = &mut self.uinput {
                u.mapper.extra_screen_shown(&places);
            }
        }
    }

    fn set_display(&mut self, id: u64, bounds: Region) {
        self.current = Some(id);
        if let Some(place) = self.current_place()
            && let Some(Some(devices)) =
                self.uinput.as_mut().and_then(|u| u.devices.get_mut(&place))
        {
            devices.set_display(id, bounds);
        }
        self.main.set_display(id, bounds);
    }

    fn release(&mut self) -> Result<(), InjectError> {
        for own in self.extras.iter_mut().filter_map(|e| e.own.as_mut()) {
            let _ = own.release();
        }
        if let Some(u) = &mut self.uinput {
            for devices in u.devices.values_mut().flatten() {
                let _ = devices.release();
            }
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
    /// The places whose devices exist, as of the last screen shown.
    shown: Arc<Mutex<BTreeSet<usize>>>,
}

impl Mapper for GnomeMapper {
    fn extra_screen_shown(&mut self, places: &BTreeSet<usize>) {
        places.clone_into(&mut gnome::lock(&self.shown));
        if self.worker.is_none() {
            let shown = self.shown.clone();
            self.worker = Worker::start("inkbridge-gnome-map", move || {
                let shown = gnome::lock(&shown).clone();
                gnome::map_extra_screens(&shown);
            });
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
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::{Mutex, MutexGuard, OnceLock};

    use ib_inject::uinput_ids;

    pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
        m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// One monitor: its connector and the [vendor, product, serial] GNOME
    /// identifies it by.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Monitor {
        pub primary: bool,
        pub connector: String,
        pub spec: [String; 3],
    }

    impl Monitor {
        /// A virtual monitor (Mutter names them `Meta-0`, `Meta-1`, …).
        pub fn is_virtual(&self) -> bool {
            self.connector.starts_with("Meta-")
        }
    }

    /// The uinput devices with a monitor mapping.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Device {
        Pen,
        Touch,
        /// The pen and touchscreen of the extra screen at a place.
        ExtraPen(usize),
        ExtraTouch(usize),
    }

    /// All our devices with a mapping: the main pair and every extra
    /// screen's.
    fn all() -> impl Iterator<Item = Device> {
        [Device::Pen, Device::Touch].into_iter().chain(
            (0..uinput_ids::EXTRA_SCREENS)
                .flat_map(|p| [Device::ExtraPen(p), Device::ExtraTouch(p)]),
        )
    }

    /// The `gsettings` schema and path of `device`'s mapping, if it has
    /// product ids.
    fn settings_path(device: Device) -> Option<String> {
        let (schema, group, product) = match device {
            Device::Pen => ("tablet", "tablets", uinput_ids::PEN),
            Device::Touch => ("touchscreen", "touchscreens", uinput_ids::TOUCH),
            Device::ExtraPen(place) => ("tablet", "tablets", uinput_ids::extra_pair(place)?.0),
            Device::ExtraTouch(place) => (
                "touchscreen",
                "touchscreens",
                uinput_ids::extra_pair(place)?.1,
            ),
        };
        Some(format!(
            "org.gnome.desktop.peripherals.{schema}:/org/gnome/desktop/peripherals/{group}/{:04x}:{product:04x}/",
            uinput_ids::VENDOR
        ))
    }

    /// The virtual monitor of each extra screen, by place: its connector,
    /// as found when the screen was added.
    #[derive(Debug, Default)]
    pub struct VirtualMonitors(Mutex<BTreeMap<usize, String>>);

    impl VirtualMonitors {
        /// The extra screen at `place` is on the monitor `connector`.
        pub fn add(&self, place: usize, connector: String) {
            lock(&self.0).insert(place, connector);
        }

        /// The extra screen at `place`, on `connector`, is gone. A newer
        /// screen at that place stays.
        pub fn remove(&self, place: usize, connector: &str) {
            let mut all = lock(&self.0);
            if all.get(&place).is_some_and(|c| c == connector) {
                all.remove(&place);
            }
        }

        fn now(&self) -> BTreeMap<usize, String> {
            lock(&self.0).clone()
        }
    }

    /// The host's extra screens' monitors.
    pub fn virtual_monitors() -> &'static VirtualMonitors {
        static ALL: OnceLock<VirtualMonitors> = OnceLock::new();
        ALL.get_or_init(VirtualMonitors::default)
    }

    /// The virtual monitor that was added between `before` and `after`;
    /// `None` unless there is exactly one.
    pub fn added_virtual(before: &[Monitor], after: &[Monitor]) -> Option<String> {
        let mut added = after
            .iter()
            .filter(|m| m.is_virtual() && !before.iter().any(|b| b.connector == m.connector));
        let first = added.next()?;
        added.next().is_none().then(|| first.connector.clone())
    }

    /// The virtual monitor added since `before`: asks `current` up to
    /// `tries` times, with `pause` in between, as the monitor may show up a
    /// moment after its stream starts. Asks nothing when `before` is empty,
    /// and stops at the first empty answer: Mutter can't be asked (not
    /// GNOME), so there is no connector to wait for.
    pub fn wait_for_added(
        before: &[Monitor],
        tries: usize,
        mut current: impl FnMut() -> Vec<Monitor>,
        mut pause: impl FnMut(),
    ) -> Option<String> {
        if before.is_empty() {
            return None;
        }
        for i in 0..tries {
            if i > 0 {
                pause();
            }
            let now = current();
            if now.is_empty() {
                return None;
            }
            if let Some(c) = added_virtual(before, &now) {
                return Some(c);
            }
        }
        None
    }

    /// Which monitor each device goes on: the main ones on the primary
    /// monitor, the extra screen's at each place on that screen's monitor
    /// (`placed`). A place `shown` whose monitor wasn't found when it was
    /// added gets the one virtual monitor no place has, if there is one.
    pub fn plan<'a>(
        monitors: &'a [Monitor],
        placed: &BTreeMap<usize, String>,
        shown: &BTreeSet<usize>,
    ) -> Vec<(Device, Option<&'a Monitor>)> {
        let primary = monitors.iter().find(|m| m.primary);
        let mut out = vec![(Device::Pen, primary), (Device::Touch, primary)];
        let unplaced = {
            let mut free = monitors
                .iter()
                .filter(|m| m.is_virtual() && !placed.values().any(|c| *c == m.connector));
            free.next().filter(|_| free.next().is_none())
        };
        let places: BTreeSet<usize> = placed.keys().chain(shown).copied().collect();
        for place in places {
            let target = match placed.get(&place) {
                Some(connector) => monitors.iter().find(|m| m.connector == *connector),
                None => unplaced,
            };
            out.push((Device::ExtraPen(place), target));
            out.push((Device::ExtraTouch(place), target));
        }
        out
    }

    /// Maps the main devices onto the primary monitor and each extra
    /// screen's onto its virtual monitor (with one there, "automatic" could
    /// pick either). Slow (it runs `gdbus` once and `gsettings` per
    /// device): never on the pen thread.
    pub fn map_extra_screens(shown: &BTreeSet<usize>) {
        let monitors = current_monitors();
        for (device, target) in plan(&monitors, &virtual_monitors().now(), shown) {
            if let Some(m) = target {
                map(device, m);
            } else {
                tracing::warn!(?device, ?monitors, "no monitor to map to");
            }
        }
    }

    /// Maps a uinput device onto monitor `m`; logs and carries on if it
    /// can't.
    fn map(device: Device, m: &Monitor) {
        let Some(path) = settings_path(device) else {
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
            .args(["set", &path, "output", &value])
            .status()
        {
            Ok(s) if s.success() => tracing::info!(?device, connector = %m.connector, "mapped"),
            other => tracing::warn!(?device, ?other, "could not map to {}", m.connector),
        }
    }

    /// All our devices back to GNOME's automatic mapping.
    pub fn reset_all() {
        for path in all().filter_map(settings_path) {
            let _ = crate::process::command("gsettings")
                .args(["reset", &path, "output"])
                .status();
        }
    }

    /// The monitors now (none if Mutter can't be asked). Slow: never on
    /// the pen thread.
    pub fn current_monitors() -> Vec<Monitor> {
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
            let path = |d| settings_path(d).unwrap();
            assert!(
                path(Device::Pen)
                    .ends_with(".tablet:/org/gnome/desktop/peripherals/tablets/494b:0001/")
            );
            assert!(
                path(Device::Touch).ends_with(
                    ".touchscreen:/org/gnome/desktop/peripherals/touchscreens/494b:0002/"
                )
            );
            assert!(
                path(Device::ExtraPen(0))
                    .ends_with(".tablet:/org/gnome/desktop/peripherals/tablets/494b:0005/")
            );
            assert!(
                path(Device::ExtraTouch(0)).ends_with(
                    ".touchscreen:/org/gnome/desktop/peripherals/touchscreens/494b:0006/"
                )
            );
            assert!(
                path(Device::ExtraPen(1))
                    .ends_with(".tablet:/org/gnome/desktop/peripherals/tablets/494b:0007/")
            );
            assert!(
                path(Device::ExtraTouch(1)).ends_with(
                    ".touchscreen:/org/gnome/desktop/peripherals/touchscreens/494b:0008/"
                )
            );
            assert_eq!(
                settings_path(Device::ExtraPen(uinput_ids::EXTRA_SCREENS)),
                None
            );
        }

        /// The reset on exit covers every extra screen's devices.
        #[test]
        fn every_device_is_reset() {
            let paths: Vec<String> = all().filter_map(settings_path).collect();
            assert_eq!(paths.len(), 2 + 2 * uinput_ids::EXTRA_SCREENS);
            let distinct: BTreeSet<&String> = paths.iter().collect();
            assert_eq!(distinct.len(), paths.len());
        }

        fn monitor(connector: &str, primary: bool) -> Monitor {
            Monitor {
                primary,
                connector: connector.into(),
                spec: [connector.into(), "p".into(), "s".into()],
            }
        }

        /// The monitor a new extra screen brought is the virtual one that
        /// wasn't there before. With none or two new ones it is unknown.
        #[test]
        fn finds_the_added_virtual_monitor() {
            let before = [monitor("DP-1", true), monitor("Meta-0", false)];
            let mut after = before.to_vec();
            after.push(monitor("HDMI-1", false));
            assert_eq!(added_virtual(&before, &after), None, "not virtual");
            after.push(monitor("Meta-1", false));
            assert_eq!(added_virtual(&before, &after).as_deref(), Some("Meta-1"));
            after.push(monitor("Meta-2", false));
            assert_eq!(added_virtual(&before, &after), None, "two at once");
        }

        /// Each extra screen's devices go on its own monitor, the main ones
        /// on the primary monitor.
        #[test]
        fn each_extra_screens_devices_go_on_its_monitor() {
            let monitors = [
                monitor("DP-1", true),
                monitor("Meta-3", false),
                monitor("Meta-4", false),
            ];
            let placed = BTreeMap::from([(0, "Meta-4".to_owned()), (1, "Meta-3".to_owned())]);
            let plan = plan(&monitors, &placed, &BTreeSet::from([0]));
            let on = |d| {
                plan.iter()
                    .find(|(device, _)| *device == d)
                    .and_then(|(_, m)| m.map(|m| m.connector.as_str()))
            };
            assert_eq!(on(Device::Pen), Some("DP-1"));
            assert_eq!(on(Device::Touch), Some("DP-1"));
            assert_eq!(on(Device::ExtraPen(0)), Some("Meta-4"));
            assert_eq!(on(Device::ExtraTouch(0)), Some("Meta-4"));
            assert_eq!(on(Device::ExtraPen(1)), Some("Meta-3"));
            assert_eq!(on(Device::ExtraTouch(1)), Some("Meta-3"));
            assert_eq!(plan.len(), 6);
        }

        /// A shown place whose monitor wasn't found when it was added gets
        /// the one virtual monitor no place has, and none if that's unclear.
        #[test]
        fn an_unplaced_screen_gets_the_only_free_virtual_monitor() {
            let mut monitors = vec![
                monitor("DP-1", true),
                monitor("Meta-0", false),
                monitor("Meta-1", false),
            ];
            let placed = BTreeMap::from([(0, "Meta-0".to_owned())]);
            let shown = BTreeSet::from([0, 1]);
            let target = |monitors: &[Monitor]| {
                plan(monitors, &placed, &shown)
                    .into_iter()
                    .find(|(d, _)| *d == Device::ExtraPen(1))
                    .and_then(|(_, m)| m.map(|m| m.connector.clone()))
            };
            assert_eq!(target(&monitors).as_deref(), Some("Meta-1"));
            monitors.push(monitor("Meta-2", false));
            assert_eq!(target(&monitors), None);
        }

        /// Mutter is asked again until the new monitor shows up, and not at
        /// all, or not again, when it can't be asked (a desktop other than
        /// GNOME), so making the screen doesn't wait there.
        #[test]
        fn waits_for_the_added_monitor_only_on_gnome() {
            let before = [monitor("DP-1", true)];
            let with_new = vec![monitor("DP-1", true), monitor("Meta-0", false)];
            let run = |before: &[Monitor], answers: Vec<Vec<Monitor>>| {
                let (mut asked, mut pauses) = (0, 0);
                let mut answers = answers.into_iter();
                let found = wait_for_added(
                    before,
                    10,
                    || {
                        asked += 1;
                        answers.next().unwrap_or_else(|| before.to_vec())
                    },
                    || pauses += 1,
                );
                (found, asked, pauses)
            };
            assert_eq!(
                run(&before, vec![before.to_vec(), with_new.clone()]),
                (Some("Meta-0".into()), 2, 1)
            );
            assert_eq!(run(&before, vec![]), (None, 10, 9), "never shows up");
            assert_eq!(run(&[], vec![with_new]), (None, 0, 0), "no Mutter before");
            assert_eq!(run(&before, vec![vec![]]), (None, 1, 0), "Mutter gone");
        }

        /// A place that is gone (in neither `placed` nor `shown`) gets no
        /// mapping, and its free monitor goes to the one shown place whose
        /// monitor wasn't found.
        #[test]
        fn a_gone_place_is_not_mapped() {
            let monitors = [monitor("DP-1", true), monitor("Meta-0", false)];
            let plan = plan(&monitors, &BTreeMap::new(), &BTreeSet::from([0]));
            let devices: Vec<Device> = plan.iter().map(|(d, _)| *d).collect();
            assert_eq!(
                devices,
                [
                    Device::Pen,
                    Device::Touch,
                    Device::ExtraPen(0),
                    Device::ExtraTouch(0)
                ]
            );
            assert!(
                plan[2..]
                    .iter()
                    .all(|(_, m)| m.is_some_and(|m| m.connector == "Meta-0"))
            );
        }

        /// A screen's monitor is forgotten when it goes, unless a newer
        /// screen at its place has another one.
        #[test]
        fn a_gone_screen_forgets_only_its_own_monitor() {
            let all = VirtualMonitors::default();
            all.add(0, "Meta-0".into());
            all.add(0, "Meta-1".into());
            all.remove(0, "Meta-0");
            assert_eq!(all.now(), BTreeMap::from([(0, "Meta-1".to_owned())]));
            all.remove(0, "Meta-1");
            assert!(all.now().is_empty());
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
        fn extra_screen_shown(&mut self, _: &BTreeSet<usize>) {}
    }

    /// Notes the places it was asked to map, each time.
    struct NotingMapper(Arc<Mutex<Vec<Vec<usize>>>>);

    impl Mapper for NotingMapper {
        fn extra_screen_shown(&mut self, places: &BTreeSet<usize>) {
            self.0
                .lock()
                .unwrap()
                .push(places.iter().copied().collect());
        }
    }

    fn set(places: &[usize]) -> BTreeSet<usize> {
        places.iter().copied().collect()
    }

    /// The fakes each place's devices record into, made when asked, and
    /// the places they were made for.
    #[derive(Clone, Default)]
    struct Places {
        devices: Arc<Mutex<BTreeMap<usize, Arc<Mutex<FakePenSink>>>>>,
        made: Arc<Mutex<Vec<usize>>>,
    }

    impl Places {
        fn maker(&self) -> MakeDevices {
            let places = self.clone();
            Box::new(move |place| {
                places.made.lock().unwrap().push(place);
                let fake = fake();
                places.devices.lock().unwrap().insert(place, fake.clone());
                Ok(Box::new(Shared(fake)) as Box<dyn PenSink>)
            })
        }

        fn at(&self, place: usize) -> Arc<Mutex<FakePenSink>> {
            self.devices.lock().unwrap()[&place].clone()
        }

        fn made(&self) -> Vec<usize> {
            self.made.lock().unwrap().clone()
        }
    }

    fn extra_at(place: usize, alive: &Arc<()>) -> DisplayRoute {
        DisplayRoute {
            extra_screen: Some(place),
            own_input: None,
            alive: Some(Arc::downgrade(alive)),
        }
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
                make_extra: Box::new(move |_| {
                    Ok(Box::new(Shared(devices.clone())) as Box<dyn PenSink>)
                }),
                mapper: Box::new(NoMapping),
            }),
        );
        sink.describe_display(
            7,
            DisplayRoute {
                extra_screen: Some(0),
                ..DisplayRoute::default()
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
                alive: None,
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
            alive: None,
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

    /// With uinput and two extra screens: each screen's pen and fingers go
    /// to the devices of its place, made once when a screen there is first
    /// shown, and every place's devices are mapped each time one is shown.
    /// Keys and scrolling stay on the main devices.
    #[test]
    fn uinput_each_extra_screen_has_its_own_devices() {
        let (main, places, mapped) = (fake(), Places::default(), Arc::default());
        let mut sink = DisplaySink::new(
            Box::new(Shared(main.clone())),
            Some(Uinput {
                make_extra: places.maker(),
                mapper: Box::new(NotingMapper(Arc::clone(&mapped))),
            }),
        );
        let (seven, eight) = (Arc::new(()), Arc::new(()));
        sink.describe_display(7, extra_at(0, &seven));
        sink.describe_display(8, extra_at(1, &eight));
        assert_eq!(places.made(), [0, 1]);
        assert_eq!(*mapped.lock().unwrap(), [vec![0], vec![0, 1]]);
        for (id, state) in [
            (7, PenState::Contact),
            (8, PenState::Hover),
            (1, PenState::Hover),
        ] {
            sink.set_display(id, BOUNDS);
            sink.emit(&sample(state), AT).unwrap();
            sink.touch(&finger()).unwrap();
            sink.key(Key::Enter, Modifiers::default()).unwrap();
        }
        let states = |f: &Arc<Mutex<FakePenSink>>| -> Vec<PenState> {
            f.lock()
                .unwrap()
                .events
                .iter()
                .map(|(s, _)| s.state)
                .collect()
        };
        assert_eq!(states(&places.at(0)), [PenState::Contact]);
        assert_eq!(states(&places.at(1)), [PenState::Hover]);
        assert_eq!(states(&main), [PenState::Hover]);
        for f in [places.at(0), places.at(1)] {
            let f = f.lock().unwrap();
            assert_eq!((f.touch_frames.len(), f.keys.len()), (1, 0));
        }
        assert_eq!(main.lock().unwrap().keys.len(), 3);
        assert_eq!(places.at(0).lock().unwrap().displays, [7]);
        assert_eq!(places.at(1).lock().unwrap().displays, [8]);

        // Shown again: mapped again, nothing made.
        sink.describe_display(8, extra_at(1, &eight));
        assert_eq!(places.made(), [0, 1]);
        assert_eq!(*mapped.lock().unwrap(), [vec![0], vec![0, 1], vec![0, 1]]);
        assert_eq!(sink.device_places(), set(&[0, 1]));
    }

    /// A place whose screen is gone is not mapped any more: the next screen
    /// shown asks to map only the places whose devices exist.
    #[test]
    fn uinput_a_gone_screens_place_is_not_mapped_again() {
        let (places, mapped) = (Places::default(), Arc::default());
        let mut sink = DisplaySink::new(
            Box::new(Shared(fake())),
            Some(Uinput {
                make_extra: places.maker(),
                mapper: Box::new(NotingMapper(Arc::clone(&mapped))),
            }),
        );
        let (seven, eight) = (Arc::new(()), Arc::new(()));
        sink.describe_display(7, extra_at(0, &seven));
        sink.describe_display(8, extra_at(1, &eight));
        drop(eight);
        sink.describe_display(7, extra_at(0, &seven));
        assert_eq!(
            *mapped.lock().unwrap(),
            [vec![0], vec![0, 1], vec![0]],
            "place 1 left out"
        );
        // A display that isn't an extra screen maps nothing.
        sink.describe_display(1, DisplayRoute::default());
        assert_eq!(mapped.lock().unwrap().len(), 3);
    }

    /// A new screen at a place reuses that place's devices (lifted out of
    /// range first). A screen that is gone frees its place's devices the
    /// next time a display is described, and a later screen there gets new
    /// ones.
    #[test]
    fn uinput_devices_are_reused_per_place_and_freed_when_the_screen_goes() {
        let (main, places) = (fake(), Places::default());
        let mut sink = DisplaySink::new(
            Box::new(Shared(main.clone())),
            Some(Uinput {
                make_extra: places.maker(),
                mapper: Box::new(NoMapping),
            }),
        );
        let (seven, eight, nine) = (Arc::new(()), Arc::new(()), Arc::new(()));
        sink.describe_display(7, extra_at(0, &seven));
        sink.describe_display(8, extra_at(1, &eight));
        let first = places.at(0);

        // Another tablet's screen at place 0: the same devices, released.
        drop(seven);
        sink.describe_display(9, extra_at(0, &nine));
        assert_eq!(places.made(), [0, 1]);
        assert_eq!(first.lock().unwrap().releases, 1);
        sink.set_display(9, BOUNDS);
        sink.emit(&sample(PenState::Hover), AT).unwrap();
        assert_eq!(first.lock().unwrap().events.len(), 1);

        // Place 1's screen goes (its grace ran out): freed once any
        // display is described.
        drop(eight);
        assert_eq!(sink.device_places(), set(&[0, 1]), "nothing looked at yet");
        sink.describe_display(0, DisplayRoute::default());
        assert_eq!(sink.device_places(), set(&[0]));
        sink.set_display(8, BOUNDS);
        sink.emit(&sample(PenState::Hover), AT).unwrap();
        assert_eq!(main.lock().unwrap().events.len(), 1, "8 is gone");

        // A new screen at place 1 gets new devices.
        let ten = Arc::new(());
        sink.describe_display(10, extra_at(1, &ten));
        assert_eq!(places.made(), [0, 1, 1]);
        assert_eq!(sink.device_places(), set(&[0, 1]));
    }

    /// Devices that can't be made leave the pen on the main devices there,
    /// and are not tried again while the screen stays.
    #[test]
    fn uinput_devices_that_fail_leave_the_pen_on_the_main_devices() {
        let (main, tries) = (fake(), Arc::new(AtomicUsize::new(0)));
        let mut sink = DisplaySink::new(
            Box::new(Shared(main.clone())),
            Some(Uinput {
                make_extra: Box::new({
                    let tries = tries.clone();
                    move |_| {
                        tries.fetch_add(1, Ordering::SeqCst);
                        Err(InjectError::Unavailable("no".into()))
                    }
                }),
                mapper: Box::new(NoMapping),
            }),
        );
        let seven = Arc::new(());
        sink.describe_display(7, extra_at(0, &seven));
        sink.describe_display(7, extra_at(0, &seven));
        assert_eq!(tries.load(Ordering::SeqCst), 1);
        sink.set_display(7, BOUNDS);
        sink.emit(&sample(PenState::Hover), AT).unwrap();
        assert_eq!(main.lock().unwrap().events.len(), 1);
        assert!(sink.device_places().is_empty());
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

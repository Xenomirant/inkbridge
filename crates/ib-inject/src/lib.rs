//! Pen injection into the host OS.
//!
//! [`PenSink`] is the boundary between platform-neutral code and the OS.
//! Backends (added per milestone, each behind `cfg(target_os)`):
//! - Windows: synthetic pointer device `PT_PEN` (M1), `SendInput` mouse fallback;
//! - macOS: `CGEvent` tablet pointer/proximity events (M4);
//! - Linux: uinput virtual tablet (Advanced option) and libei pointer (M3).
//!
//! [`FakePenSink`] records events for tests and the CI loopback pipeline.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod linux_keys;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
mod macos_keys;
mod pinch;
#[cfg(all(target_os = "linux", feature = "wayland"))]
mod portal;
mod primary;
mod tracker;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
mod windows_keys;

#[cfg(target_os = "linux")]
pub use linux::UinputPenSink;
#[cfg(target_os = "macos")]
pub use macos::{MacPenSink, main_display, pen_access_granted};
pub use pinch::{POINTS_PER_DOUBLING, PinchZoom, ZoomStep};
#[cfg(all(target_os = "linux", feature = "wayland"))]
pub use portal::PortalPointerSink;
pub use primary::PrimaryTouch;
pub use tracker::{PenTracker, Step};
#[cfg(windows)]
pub use windows::WindowsPenSink;

use ib_geometry::DesktopPoint;
use ib_protocol::{Key, Modifiers, PenFeatures, PenSample, TouchPhase};

/// Ids of the Linux uinput virtual devices. Desktops keep per-device
/// settings by vendor and product (GNOME maps a pen tablet or a touchscreen
/// to a monitor that way), so ours are fixed and distinct. Plain numbers, on
/// every OS, so host code that maps the devices can be tested anywhere.
pub mod uinput_ids {
    /// Vendor id of all our virtual devices (on the virtual bus).
    pub const VENDOR: u16 = 0x494b;
    /// The pen and touchscreen on the main display.
    pub const PEN: u16 = 0x0001;
    pub const TOUCH: u16 = 0x0002;
    pub const KEYBOARD: u16 = 0x0003;
    pub const SCROLL: u16 = 0x0004;
    /// How many extra screens can have a pen and touchscreen of their own.
    pub const EXTRA_SCREENS: usize = 8;

    /// The pen and touchscreen product ids of the extra screen at `place`
    /// (its [`DisplayRoute::extra_screen`](crate::DisplayRoute)): `0005`
    /// and `0006` at place 0, then the next two per place. Each extra
    /// screen has a set of its own, mapped to its monitor, so the pen
    /// moving between the displays needs no new mapping. `None` from
    /// [`EXTRA_SCREENS`] on.
    pub fn extra_pair(place: usize) -> Option<(u16, u16)> {
        if place >= EXTRA_SCREENS {
            return None;
        }
        let pen = 0x0005 + 2 * u16::try_from(place).ok()?;
        Some((pen, pen + 1))
    }
}

/// How input reaches a display, as the host knows it. See
/// [`PenSink::describe_display`].
#[derive(Default)]
pub struct DisplayRoute {
    /// The display is one of the host's extra screens (a virtual monitor
    /// it made, one per tablet): its place among them, from 0. Two extra
    /// screens that exist at once have different places, so a backend can
    /// keep input devices per place.
    pub extra_screen: Option<usize>,
    /// The display's own input backend, when input has to go through one
    /// (Linux: the portal session of the virtual monitor).
    pub own_input: Option<Box<dyn PenSink>>,
    /// For an extra screen: upgrades while the screen exists. Once it
    /// can't, a backend may free what it keeps for that screen.
    pub alive: Option<std::sync::Weak<()>>,
}

impl std::fmt::Debug for DisplayRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DisplayRoute")
            .field("extra_screen", &self.extra_screen)
            .field("own_input", &self.own_input.as_ref().map(|s| s.name()))
            .field("alive", &self.alive.as_ref().map(|a| a.strong_count() > 0))
            .finish()
    }
}

/// One finger of a touch frame, already mapped to desktop coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TouchPoint {
    pub id: u8,
    pub at: DesktopPoint,
    pub phase: TouchPhase,
}

/// The best pen backend available on this OS. `desktop` is the bounding box
/// of all monitors in physical pixels (needed by absolute-device backends).
pub fn platform_sink(desktop: ib_geometry::Region) -> Result<Box<dyn PenSink>, InjectError> {
    #[cfg(windows)]
    {
        let _ = desktop;
        Ok(Box::new(WindowsPenSink::new()?))
    }
    #[cfg(target_os = "linux")]
    {
        Ok(Box::new(UinputPenSink::new(desktop)?))
    }
    #[cfg(target_os = "macos")]
    {
        let _ = desktop;
        Ok(Box::new(MacPenSink::new()))
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = desktop;
        Err(InjectError::Unavailable(
            "no pen backend for this OS".into(),
        ))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum InjectError {
    /// The backend isn't usable on this system (missing API, no access to
    /// a device). The message is shown to the user with a fix.
    #[error("pen injection unavailable: {0}")]
    Unavailable(String),
    /// The OS hasn't allowed this app to post input (macOS: the
    /// Accessibility permission). The message says where to allow it.
    #[error("pen injection not allowed: {0}")]
    PermissionDenied(String),
    /// The OS rejected one event; the session continues.
    #[error("pen event rejected by the OS: {0}")]
    Rejected(String),
}

impl InjectError {
    /// The backend has no such input (touch, typing…).
    pub fn unsupported(what: &str) -> Self {
        Self::Unavailable(format!("{what} not supported by this input backend"))
    }
}

/// A destination for pen events on the host.
///
/// Implementations must be cheap per call: `emit` runs on the dedicated
/// high-priority pen thread for every sample.
pub trait PenSink: Send {
    /// Human-readable backend name for diagnostics ("windows-pointer").
    fn name(&self) -> &'static str;

    /// Axes this backend can actually deliver to applications.
    fn features(&self) -> PenFeatures;

    /// Injects one sanitised sample at a desktop position.
    fn emit(&mut self, sample: &PenSample, at: DesktopPoint) -> Result<(), InjectError>;

    /// Puts the pen on another display (an id from the capture backend's
    /// display list, with its size in pixels): desktop positions are
    /// relative to it from now on. Backends that address the whole desktop
    /// ignore this.
    fn set_display(&mut self, _id: u64, _bounds: ib_geometry::Region) {}

    /// What the host knows about display `id`, from the session that shows
    /// it, before the pen goes there with [`set_display`](Self::set_display).
    /// So a backend needs no lookup when the pen moves. Runs on the pen
    /// thread and must not block. Most backends ignore it.
    fn describe_display(&mut self, _id: u64, _route: DisplayRoute) {}

    /// Lifts the pen and leaves proximity. Called on disconnect, session end
    /// and errors, so no button or contact can stay "stuck" on the desktop.
    fn release(&mut self) -> Result<(), InjectError>;

    /// Finger gestures and the pointer, if this backend has them.
    fn pointer(&mut self) -> Option<&mut dyn PointerSink> {
        None
    }

    /// Typing, if this backend can type.
    fn keys(&mut self) -> Option<&mut dyn KeySink> {
        None
    }
}

/// Finger gestures and the mouse pointer.
pub trait PointerSink: Send {
    /// Whether [`PointerSink::touch`] reaches the computer as real touch
    /// (the OS and its apps see a touchscreen: panning, zooming, rotating).
    /// Backends that only emulate a pinch (macOS: Ctrl + scroll) say no, and
    /// the tablet then sends two-finger scrolling as `scroll`.
    fn native_touch(&mut self) -> bool {
        false
    }

    /// Injects one multi-finger touch frame (all fingers of the gesture).
    /// The OS turns it into native panning, inertia and pinch-zoom.
    fn touch(&mut self, _frame: &[TouchPoint]) -> Result<(), InjectError> {
        Err(InjectError::Unavailable(
            "touch input not supported by this backend".into(),
        ))
    }

    /// Scrolls the window under the pointer by a content movement in desktop
    /// pixels (positive `dy` = content moves down, i.e. scroll up; positive
    /// `dx` = content moves right, i.e. scroll left).
    fn scroll(&mut self, dx_px: f64, dy_px: f64) -> Result<(), InjectError>;

    /// The scroll gesture is over: the fingers lifted and any inertia has
    /// stopped. Backends whose OS models scrolls as gestures (the Wayland
    /// portal's `finish`) end it here; the rest ignore it.
    fn scroll_end(&mut self) -> Result<(), InjectError> {
        Ok(())
    }

    /// Moves the mouse pointer (so scrolling targets the window under the
    /// fingers).
    fn move_pointer(&mut self, _at: DesktopPoint) -> Result<(), InjectError> {
        Ok(())
    }
}

/// Typing on the computer.
pub trait KeySink: Send {
    /// Types `text` into the focused window, as characters (independent of
    /// the computer's keyboard layout). `\n` presses Enter.
    fn type_text(&mut self, text: &str) -> Result<(), InjectError>;

    /// Presses and releases `key` while holding `modifiers`.
    fn key(&mut self, key: Key, modifiers: Modifiers) -> Result<(), InjectError>;
}

/// Records everything it receives. Used by tests and the loopback pipeline.
#[derive(Debug, Default)]
pub struct FakePenSink {
    pub events: Vec<(PenSample, DesktopPoint)>,
    pub touch_frames: Vec<Vec<TouchPoint>>,
    pub scrolls: Vec<(f64, f64)>,
    /// Number of [`PenSink::scroll_end`] calls.
    pub scroll_ends: usize,
    pub pointer_moves: Vec<DesktopPoint>,
    pub typed: Vec<String>,
    pub keys: Vec<(Key, Modifiers)>,
    pub releases: usize,
    /// The displays [`PenSink::set_display`] put the pen on, in order.
    pub displays: Vec<u64>,
}

impl PenSink for FakePenSink {
    fn name(&self) -> &'static str {
        "fake"
    }

    fn features(&self) -> PenFeatures {
        PenFeatures {
            pressure: true,
            tilt: true,
            rotation: true,
            hover: true,
            eraser: true,
            barrel_button: true,
        }
    }

    fn emit(&mut self, sample: &PenSample, at: DesktopPoint) -> Result<(), InjectError> {
        self.events.push((*sample, at));
        Ok(())
    }

    fn set_display(&mut self, id: u64, _bounds: ib_geometry::Region) {
        self.displays.push(id);
    }

    fn release(&mut self) -> Result<(), InjectError> {
        self.releases += 1;
        Ok(())
    }

    fn pointer(&mut self) -> Option<&mut dyn PointerSink> {
        Some(self)
    }

    fn keys(&mut self) -> Option<&mut dyn KeySink> {
        Some(self)
    }
}

impl PointerSink for FakePenSink {
    fn native_touch(&mut self) -> bool {
        true
    }

    fn touch(&mut self, frame: &[TouchPoint]) -> Result<(), InjectError> {
        self.touch_frames.push(frame.to_vec());
        Ok(())
    }

    fn scroll(&mut self, dx_px: f64, dy_px: f64) -> Result<(), InjectError> {
        self.scrolls.push((dx_px, dy_px));
        Ok(())
    }

    fn scroll_end(&mut self) -> Result<(), InjectError> {
        self.scroll_ends += 1;
        Ok(())
    }

    fn move_pointer(&mut self, at: DesktopPoint) -> Result<(), InjectError> {
        self.pointer_moves.push(at);
        Ok(())
    }
}

impl KeySink for FakePenSink {
    fn type_text(&mut self, text: &str) -> Result<(), InjectError> {
        self.typed.push(text.to_owned());
        Ok(())
    }

    fn key(&mut self, key: Key, modifiers: Modifiers) -> Result<(), InjectError> {
        self.keys.push((key, modifiers));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::uinput_ids;

    /// Each extra screen's pen and touchscreen have ids of their own, apart
    /// from the main devices' and from every other extra screen's, and
    /// place 0 keeps the ids of the one extra screen before.
    #[test]
    fn each_extra_screen_has_its_own_product_ids() {
        assert_eq!(uinput_ids::extra_pair(0), Some((0x0005, 0x0006)));
        let mut seen = vec![
            uinput_ids::PEN,
            uinput_ids::TOUCH,
            uinput_ids::KEYBOARD,
            uinput_ids::SCROLL,
        ];
        for place in 0..uinput_ids::EXTRA_SCREENS {
            let (pen, touch) = uinput_ids::extra_pair(place).unwrap();
            for id in [pen, touch] {
                assert!(!seen.contains(&id), "{id:04x} at place {place}");
                seen.push(id);
            }
        }
        assert_eq!(uinput_ids::extra_pair(uinput_ids::EXTRA_SCREENS), None);
    }
}

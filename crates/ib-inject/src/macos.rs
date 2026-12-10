//! macOS pen backend: `CGEvent` mouse events with the tablet-point subtype
//! (pressure, tilt, rotation) plus tablet proximity events (pen or eraser).
//!
//! No driver or admin rights: posting events needs the **Accessibility**
//! permission, granted once in System Settings to the app that runs the host
//! (the terminal app when started from a terminal).
//!
//! Applications decide what they read: most drawing apps use the tablet
//! fields, some only see a mouse. A virtual HID tablet would need a
//! DriverKit entitlement (see `docs/architecture.md`).

use ib_geometry::{DesktopPoint, Region};
use ib_protocol::{Buttons, Key, Modifiers, PenFeatures, PenSample, PenState, Tool};
use objc2_core_foundation::CGPoint;
use objc2_core_graphics::{
    CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayMode, CGEvent, CGEventField, CGEventFlags,
    CGEventMouseSubtype, CGEventTapLocation, CGEventType, CGMainDisplayID, CGMouseButton,
    CGPreflightPostEventAccess, CGRequestPostEventAccess, CGScrollEventUnit,
};

use std::time::{Duration, Instant};

use crate::tracker::{PenTracker, Step};
use crate::{InjectError, KeySink, PenSink, PinchZoom, PointerSink, TouchPoint};

/// Any non-zero id; ties point events to the proximity event of our "tablet".
const DEVICE_ID: i64 = 1;
/// `NSPointingDeviceType` values carried by proximity events.
const POINTER_PEN: i64 = 1;
const POINTER_ERASER: i64 = 3;
/// `NX_TABLET_CAPABILITY_*`: device id, absolute x/y, buttons, tilt x/y,
/// pressure, rotation.
const CAPABILITIES: i64 = 0x0001 | 0x0002 | 0x0004 | 0x0040 | 0x0080 | 0x0100 | 0x0400 | 0x2000;

/// Main display: bounds in physical pixels and the pixels-per-point scale
/// (2.0 on Retina panels in their default mode).
pub fn main_display() -> (Region, f64) {
    display(CGMainDisplayID())
}

/// The same for any display, by its Core Graphics id.
fn display(id: u32) -> (Region, f64) {
    let points = CGDisplayBounds(id).size;
    let mode = CGDisplayCopyDisplayMode(id);
    let mode = mode.as_deref();
    let (w, h) = (
        CGDisplayMode::pixel_width(mode),
        CGDisplayMode::pixel_height(mode),
    );
    let scale = if w > 0 && points.width > 0.0 {
        w as f64 / points.width
    } else {
        1.0
    };
    let region = Region {
        x: 0,
        y: 0,
        width: u32::try_from(w).unwrap_or(0),
        height: u32::try_from(h).unwrap_or(0),
    };
    (region, scale)
}

/// The mouse event that carries one tracker step, or `None` when the step
/// only leaves proximity. `right` selects the right button (barrel held
/// when the stroke started).
fn mouse_event(step: Step, right: bool) -> Option<(CGEventType, CGMouseButton)> {
    if !step.in_range {
        return None;
    }
    let button = if right {
        CGMouseButton::Right
    } else {
        CGMouseButton::Left
    };
    let ty = match (step.down, step.up, step.in_contact, right) {
        (true, _, _, false) => CGEventType::LeftMouseDown,
        (true, _, _, true) => CGEventType::RightMouseDown,
        (_, true, _, false) => CGEventType::LeftMouseUp,
        (_, true, _, true) => CGEventType::RightMouseUp,
        (_, _, true, false) => CGEventType::LeftMouseDragged,
        (_, _, true, true) => CGEventType::RightMouseDragged,
        _ => return Some((CGEventType::MouseMoved, CGMouseButton::Left)),
    };
    Some((ty, button))
}

/// Tilt in degrees (ours: towards +x / +y, y pointing down the screen) to
/// the tablet fields' `-1..=1`, where positive y tilts away from the user.
fn tilt_fields(sample: &PenSample) -> (f64, f64) {
    (
        f64::from(sample.tilt_x) / 90.0,
        -f64::from(sample.tilt_y) / 90.0,
    )
}

/// Splits `acc + delta` into whole scroll units and the fraction to carry.
fn whole_units(acc: &mut f64, delta: f64) -> i32 {
    let total = *acc + delta;
    let whole = total.trunc();
    *acc = total - whole;
    whole as i32
}

/// Where the pen's display is on the desktop. macOS moves displays when one
/// is added (another tablet's extra screen) or the user rearranges them, so
/// the corner is looked up again each time the pen comes into range and
/// when a scroll places the pointer: once per stroke, hover or gesture, not
/// per sample (a lookup takes about 15 µs).
#[derive(Debug)]
struct Placement {
    /// The display, `None` for the main one (whose corner is always 0, 0).
    display: Option<u32>,
    /// Its top-left corner in global points.
    origin: CGPoint,
}

impl Placement {
    /// Looks the display's corner up again with `corner`.
    fn refresh(&mut self, corner: impl Fn(u32) -> CGPoint) {
        if let Some(id) = self.display {
            self.origin = corner(id);
        }
    }
}

fn corner_of(id: u32) -> CGPoint {
    CGDisplayBounds(id).origin
}

#[derive(Debug)]
pub struct MacPenSink {
    /// Physical pixels per point of the display the pen works on.
    scale: f64,
    /// That display's place on the desktop.
    place: Placement,
    tracker: PenTracker,
    /// Tool announced by the last proximity-enter event, if in proximity.
    proximity: Option<Tool>,
    /// The current stroke uses the right button.
    right: bool,
    last: CGPoint,
    scroll_carry: (f64, f64),
    /// A pinch on the tablet, zooming as Ctrl + scroll.
    pinch: PinchZoom,
    access: Access,
    /// Where key and zoom events go: the focused app, or (tests) one process.
    key_target: Option<i32>,
}

/// Whether macOS lets this process post input events (the Accessibility
/// permission). Never shows a prompt.
pub fn pen_access_granted() -> bool {
    CGPreflightPostEventAccess()
}

/// How often a missing permission is checked again while the pen is used.
const ACCESS_RECHECK: Duration = Duration::from_secs(1);

/// The Accessibility permission, asked for when the pen is first used
/// rather than when the host starts.
#[derive(Debug, Default)]
struct Access {
    granted: bool,
    asked: bool,
    checked: Option<Instant>,
}

impl Access {
    /// `Ok(true)`: events may be posted. `Ok(false)`: not yet, drop the
    /// event quietly. `Err`: the system prompt was just shown (once).
    fn ready(&mut self) -> Result<bool, InjectError> {
        if self.granted {
            return Ok(true);
        }
        if self.checked.is_some_and(|t| t.elapsed() < ACCESS_RECHECK) {
            return Ok(false);
        }
        self.checked = Some(Instant::now());
        if pen_access_granted() {
            self.granted = true;
            return Ok(true);
        }
        if self.asked {
            return Ok(false);
        }
        self.asked = true;
        // Shows the system prompt (once per app).
        CGRequestPostEventAccess();
        Err(InjectError::PermissionDenied(
            "macOS is asking for the Accessibility permission, which Inkbridge uses only to \
             move the pointer and draw with your pen. Allow it in System Settings > Privacy & \
             Security > Accessibility for Inkbridge (or, for inkbridge-host, your terminal \
             app). If the pen still does nothing afterwards, start it again"
                .into(),
        ))
    }
}

impl Default for MacPenSink {
    fn default() -> Self {
        Self::new()
    }
}

impl MacPenSink {
    /// Never prompts: the Accessibility permission is requested when the
    /// first pen event arrives.
    pub fn new() -> Self {
        Self::with_scale(main_display().1)
    }

    /// A pen for another display than the main one: desktop pixels are
    /// then relative to that display's top-left corner.
    pub fn on_display(id: u32) -> Self {
        let mut sink = Self::with_scale(1.0);
        sink.use_display(id);
        sink
    }

    fn use_display(&mut self, id: u32) {
        let scale = display(id).1;
        self.scale = if scale > 0.0 { scale } else { 1.0 };
        self.place = Placement {
            display: Some(id),
            origin: corner_of(id),
        };
    }

    fn with_scale(scale: f64) -> Self {
        Self {
            scale: if scale > 0.0 { scale } else { 1.0 },
            place: Placement {
                display: None,
                origin: CGPoint { x: 0.0, y: 0.0 },
            },
            tracker: PenTracker::new(),
            proximity: None,
            right: false,
            last: CGPoint { x: 0.0, y: 0.0 },
            scroll_carry: (0.0, 0.0),
            pinch: PinchZoom::default(),
            access: Access::default(),
            key_target: None,
        }
    }

    /// Desktop pixels to global display points.
    fn to_points(&self, at: DesktopPoint) -> CGPoint {
        CGPoint {
            x: self.place.origin.x + at.x / self.scale,
            y: self.place.origin.y + at.y / self.scale,
        }
    }

    /// Presses or releases Control for a pinch's zoom scrolls.
    fn zoom_key(&self, down: bool) -> Result<(), InjectError> {
        let (code, flags) = crate::macos_keys::CONTROL_DOWN;
        self.post_key(code, down, if down { flags } else { 0 }, None)
    }

    /// Posts one key event with exactly `flags`, so modifiers held on the
    /// Mac's own keyboard don't change what the tablet typed.
    fn post_key(
        &self,
        code: u16,
        down: bool,
        flags: u64,
        text: Option<&[u16]>,
    ) -> Result<(), InjectError> {
        let event = CGEvent::new_keyboard_event(None, code, down);
        let Some(e) = event.as_deref() else {
            return Err(InjectError::Rejected("could not create the event".into()));
        };
        CGEvent::set_flags(Some(e), CGEventFlags(flags));
        if let Some(units) = text {
            // SAFETY: `units` is a live slice of `units.len()` UTF-16 units.
            unsafe {
                CGEvent::keyboard_set_unicode_string(Some(e), units.len() as _, units.as_ptr());
            };
        }
        match self.key_target {
            Some(pid) => CGEvent::post_to_pid(pid, Some(e)),
            None => CGEvent::post(CGEventTapLocation::HIDEventTap, Some(e)),
        }
        Ok(())
    }

    /// Sends key events to process `pid` only, wherever the focus is (for
    /// tests that must not type into the user's apps).
    #[cfg(test)]
    pub(crate) fn keys_to_process(&mut self, pid: i32) {
        self.key_target = Some(pid);
    }

    fn post(event: Option<&CGEvent>) -> Result<(), InjectError> {
        if event.is_none() {
            return Err(InjectError::Rejected("could not create the event".into()));
        }
        CGEvent::post(CGEventTapLocation::HIDEventTap, event);
        Ok(())
    }

    fn post_proximity(&mut self, entering: Option<Tool>) -> Result<(), InjectError> {
        let event = CGEvent::new(None);
        let e = event.as_deref();
        CGEvent::set_type(e, CGEventType::TabletProximity);
        CGEvent::set_location(e, self.last);
        let int = |f, v| CGEvent::set_integer_value_field(e, f, v);
        int(
            CGEventField::TabletProximityEventEnterProximity,
            i64::from(entering.is_some()),
        );
        let tool = entering.or(self.proximity).unwrap_or_default();
        int(
            CGEventField::TabletProximityEventPointerType,
            match tool {
                Tool::Pen => POINTER_PEN,
                Tool::Eraser => POINTER_ERASER,
            },
        );
        int(CGEventField::TabletProximityEventDeviceID, DEVICE_ID);
        int(CGEventField::TabletProximityEventPointerID, DEVICE_ID);
        int(CGEventField::TabletProximityEventSystemTabletID, DEVICE_ID);
        int(
            CGEventField::TabletProximityEventCapabilityMask,
            CAPABILITIES,
        );
        self.proximity = entering;
        Self::post(e)
    }

    fn post_point(
        &self,
        ty: CGEventType,
        button: CGMouseButton,
        sample: &PenSample,
        in_contact: bool,
    ) -> Result<(), InjectError> {
        let event = CGEvent::new_mouse_event(None, ty, self.last, button);
        let e = event.as_deref();
        let pressure = if in_contact {
            f64::from(sample.pressure)
        } else {
            0.0
        };
        let (tilt_x, tilt_y) = tilt_fields(sample);
        let barrel = sample.buttons.contains(Buttons::BARREL);
        let int = |f, v| CGEvent::set_integer_value_field(e, f, v);
        let double = |f, v| CGEvent::set_double_value_field(e, f, v);
        int(
            CGEventField::MouseEventSubtype,
            i64::from(CGEventMouseSubtype::TabletPoint.0),
        );
        int(CGEventField::TabletEventDeviceID, DEVICE_ID);
        int(
            CGEventField::TabletEventPointButtons,
            i64::from(in_contact) | (i64::from(barrel) << 1),
        );
        if ty != CGEventType::MouseMoved {
            int(CGEventField::MouseEventClickState, 1);
        }
        double(CGEventField::MouseEventPressure, pressure);
        double(CGEventField::TabletEventPointPressure, pressure);
        double(CGEventField::TabletEventTiltX, tilt_x);
        double(CGEventField::TabletEventTiltY, tilt_y);
        double(
            CGEventField::TabletEventRotation,
            f64::from(sample.rotation),
        );
        Self::post(e)
    }

    fn apply(&mut self, steps: &[Step], sample: &PenSample) -> Result<(), InjectError> {
        for &step in steps {
            if step.down {
                self.right = sample.buttons.contains(Buttons::BARREL);
            }
            let Some((ty, button)) = mouse_event(step, self.right) else {
                if self.proximity.is_some() {
                    self.post_proximity(None)?;
                }
                continue;
            };
            if self.proximity != Some(sample.tool) {
                if self.proximity.is_some() {
                    self.post_proximity(None)?;
                }
                self.post_proximity(Some(sample.tool))?;
            }
            self.post_point(ty, button, sample, step.in_contact)?;
        }
        Ok(())
    }
}

impl PenSink for MacPenSink {
    fn name(&self) -> &'static str {
        "macos-cgevent"
    }

    fn set_display(&mut self, id: u64, bounds: Region) {
        let Ok(id) = u32::try_from(id) else { return };
        self.use_display(id);
        // The caller's pixel size wins: Core Graphics has no mode (so no
        // scale) for a display that appeared after the host started.
        let points = CGDisplayBounds(id).size.width;
        if bounds.width > 0 && points > 0.0 {
            self.scale = f64::from(bounds.width) / points;
        }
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
        if !self.access.ready()? {
            return Ok(());
        }
        if self.proximity.is_none() {
            // The pen comes into range: its display may have moved since.
            self.place.refresh(corner_of);
        }
        self.last = self.to_points(at);
        let steps = self.tracker.step(sample.state);
        self.apply(&steps, sample)
    }

    fn release(&mut self) -> Result<(), InjectError> {
        if self.pinch.end() && self.access.ready()? {
            self.zoom_key(false)?;
        }
        let steps = self.tracker.step(PenState::OutOfRange);
        self.apply(&steps, &PenSample::default())
    }

    fn pointer(&mut self) -> Option<&mut dyn PointerSink> {
        Some(self)
    }

    fn keys(&mut self) -> Option<&mut dyn KeySink> {
        Some(self)
    }
}

impl PointerSink for MacPenSink {
    /// A pinch zooms as Ctrl + scroll: macOS has no documented way to post
    /// a pinch gesture, and apps that zoom understand this one. Control is
    /// pressed and released as a key around the pinch's scrolls (see
    /// [`PinchZoom`]).
    fn touch(&mut self, frame: &[TouchPoint]) -> Result<(), InjectError> {
        let step = self.pinch.frame(frame);
        if !self.access.ready()? {
            return Ok(());
        }
        if step.press {
            self.zoom_key(true)?;
        }
        if step.scroll != 0 {
            let event = CGEvent::new_scroll_wheel_event2(
                None,
                CGScrollEventUnit::Pixel,
                1,
                step.scroll,
                0,
                0,
            );
            let Some(e) = event.as_deref() else {
                return Err(InjectError::Rejected("could not create the event".into()));
            };
            CGEvent::set_flags(Some(e), CGEventFlags::MaskControl);
            match self.key_target {
                Some(pid) => CGEvent::post_to_pid(pid, Some(e)),
                None => CGEvent::post(CGEventTapLocation::HIDEventTap, Some(e)),
            }
        }
        if step.release {
            self.zoom_key(false)?;
        }
        Ok(())
    }

    fn scroll(&mut self, dx_px: f64, dy_px: f64) -> Result<(), InjectError> {
        if !self.access.ready()? {
            return Ok(());
        }
        // Scroll-wheel events count in points; positive = content moves
        // down / right, the same as our convention.
        let dy = whole_units(&mut self.scroll_carry.1, dy_px / self.scale);
        let dx = whole_units(&mut self.scroll_carry.0, dx_px / self.scale);
        if dx == 0 && dy == 0 {
            return Ok(());
        }
        let event = CGEvent::new_scroll_wheel_event2(None, CGScrollEventUnit::Pixel, 2, dy, dx, 0);
        Self::post(event.as_deref())
    }

    fn move_pointer(&mut self, at: DesktopPoint) -> Result<(), InjectError> {
        if !self.access.ready()? {
            return Ok(());
        }
        // Once per gesture: its display may have moved since the last one.
        self.place.refresh(corner_of);
        let event = CGEvent::new_mouse_event(
            None,
            CGEventType::MouseMoved,
            self.to_points(at),
            CGMouseButton::Left,
        );
        Self::post(event.as_deref())
    }
}

impl KeySink for MacPenSink {
    fn type_text(&mut self, text: &str) -> Result<(), InjectError> {
        if !self.access.ready()? {
            return Ok(());
        }
        for piece in crate::macos_keys::text_pieces(text) {
            match piece {
                crate::macos_keys::TextPiece::Key(code) => {
                    self.post_key(code, true, 0, None)?;
                    self.post_key(code, false, 0, None)?;
                }
                crate::macos_keys::TextPiece::Char(units) => {
                    // Key code 0 with the character attached: apps take the
                    // character, whatever key the code stands for.
                    self.post_key(0, true, 0, Some(&units))?;
                    self.post_key(0, false, 0, Some(&units))?;
                }
            }
        }
        Ok(())
    }

    fn key(&mut self, key: Key, modifiers: Modifiers) -> Result<(), InjectError> {
        if !self.access.ready()? {
            return Ok(());
        }
        let strokes = crate::macos_keys::key_strokes(key, modifiers)
            .ok_or_else(|| crate::macos_keys::unknown_key(key))?;
        for s in strokes {
            self.post_key(s.code, s.down, s.flags, None)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn steps(states: &[PenState]) -> Vec<Step> {
        let mut t = PenTracker::new();
        states.iter().flat_map(|s| t.step(*s)).collect()
    }

    /// A display that moved (an extra screen was added next to it) is
    /// found where it is now; the main display stays at 0, 0.
    #[test]
    fn a_moved_display_is_found_where_it_is_now() {
        let at = |x| CGPoint { x, y: 0.0 };
        let mut place = Placement {
            display: Some(2),
            origin: at(1512.0),
        };
        place.refresh(|_| at(-2560.0));
        assert_eq!(place.origin.x, -2560.0);
        let mut main = Placement {
            display: None,
            origin: at(0.0),
        };
        main.refresh(|_| at(99.0));
        assert_eq!(main.origin.x, 0.0);
    }

    /// A sink for a display takes that display's corner from the desktop
    /// (the main display's is always 0, 0).
    #[test]
    fn a_sink_on_a_display_takes_its_corner() {
        let main = CGMainDisplayID();
        let sink = MacPenSink::on_display(main);
        assert_eq!(sink.place.display, Some(main));
        assert_eq!((sink.place.origin.x, sink.place.origin.y), (0.0, 0.0));
    }

    #[test]
    fn stroke_maps_to_move_down_drag_up_and_leave() {
        use PenState::{Contact, Hover, OutOfRange};
        let types: Vec<_> = steps(&[Hover, Contact, Contact, Hover, OutOfRange])
            .into_iter()
            .map(|s| mouse_event(s, false).map(|(t, _)| t))
            .collect();
        assert_eq!(
            types,
            vec![
                Some(CGEventType::MouseMoved),
                Some(CGEventType::LeftMouseDown),
                Some(CGEventType::LeftMouseDragged),
                Some(CGEventType::LeftMouseUp),
                None,
            ]
        );
    }

    #[test]
    fn barrel_stroke_uses_the_right_button_but_hover_stays_a_plain_move() {
        use PenState::{Contact, Hover};
        let ev: Vec<_> = steps(&[Hover, Contact, Contact, Hover])
            .into_iter()
            .map(|s| mouse_event(s, true).unwrap())
            .collect();
        assert_eq!(ev[0], (CGEventType::MouseMoved, CGMouseButton::Left));
        assert_eq!(ev[1], (CGEventType::RightMouseDown, CGMouseButton::Right));
        assert_eq!(
            ev[2],
            (CGEventType::RightMouseDragged, CGMouseButton::Right)
        );
        assert_eq!(ev[3], (CGEventType::RightMouseUp, CGMouseButton::Right));
    }

    #[test]
    fn pixels_become_points_on_a_retina_display() {
        let sink = MacPenSink::with_scale(2.0);
        let p = sink.to_points(DesktopPoint {
            x: 3024.0,
            y: 982.0,
        });
        assert!((p.x - 1512.0).abs() < f64::EPSILON && (p.y - 491.0).abs() < f64::EPSILON);
        // A display to the left of and above the main one.
        let mut second = MacPenSink::with_scale(1.0);
        second.place.origin = CGPoint {
            x: -2560.0,
            y: -300.0,
        };
        let p = second.to_points(DesktopPoint { x: 100.0, y: 50.0 });
        assert!((p.x + 2460.0).abs() < f64::EPSILON && (p.y + 250.0).abs() < f64::EPSILON);
        let unscaled = MacPenSink::with_scale(0.0).to_points(DesktopPoint { x: 7.0, y: 9.0 });
        assert!((unscaled.x - 7.0).abs() < f64::EPSILON);
    }

    #[test]
    fn tilt_is_normalised_and_y_is_flipped() {
        let s = PenSample {
            tilt_x: 45.0,
            tilt_y: 90.0,
            ..PenSample::default()
        };
        assert_eq!(tilt_fields(&s), (0.5, -1.0));
    }

    #[test]
    fn small_scroll_deltas_accumulate_instead_of_vanishing() {
        let mut acc = 0.0;
        let sent: i32 = (0..10).map(|_| whole_units(&mut acc, 0.4)).sum();
        assert_eq!(sent, 4);
        let mut acc = 0.0;
        assert_eq!(whole_units(&mut acc, -2.5), -2);
        assert_eq!(whole_units(&mut acc, -0.5), -1);
    }

    /// Types text and shortcuts into a small app that records the key
    /// events it gets (`tests/key_receiver.swift`). The events go to that
    /// process only, so nothing is typed into the app you are using.
    /// Needs Xcode's `swiftc` and the Accessibility permission for the
    /// terminal app. Run with:
    /// `cargo test -p ib-inject --lib keys_reach_an_app -- --ignored --nocapture`
    #[test]
    #[ignore = "posts key events to a helper app; needs swiftc and Accessibility"]
    fn keys_reach_an_app() -> Result<(), Box<dyn std::error::Error>> {
        use std::io::BufRead;
        let dir = std::env::temp_dir().join(format!("inkbridge-keys-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let receiver = dir.join("key_receiver");
        let built = std::process::Command::new("swiftc")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/key_receiver.swift"
            ))
            .arg("-o")
            .arg(&receiver)
            .status()?;
        assert!(built.success(), "swiftc failed");
        let mut child = std::process::Command::new(&receiver)
            .arg("4")
            .stdout(std::process::Stdio::piped())
            .spawn()?;
        let mut lines = std::io::BufReader::new(child.stdout.take().unwrap()).lines();
        assert_eq!(lines.next().transpose()?.as_deref(), Some("ready"));

        let mut sink = MacPenSink::with_scale(1.0);
        sink.keys_to_process(i32::try_from(child.id())?);
        sink.type_text("hi Жё😀\n")?;
        sink.key(Key::Char('c'), Modifiers::META)?;
        sink.key(Key::Char('?'), Modifiers::CTRL)?;
        sink.key(Key::Left, Modifiers::SHIFT)?;
        sink.key(Key::Meta, Modifiers::META)?;
        let got: Vec<String> = lines.map_while(Result::ok).collect();
        let _ = child.wait();
        println!("{got:#?}");
        let typed: String = got
            .iter()
            .take(6)
            .filter_map(|l| l.splitn(3, ' ').nth(2))
            .collect();
        assert_eq!(typed, "hi Жё😀");
        // (The line reader drops Return's "\r" as a line ending.)
        assert!(got[6].starts_with("36 - "), "Return: {}", got[6]);
        assert_eq!(got[7], "8 cmd+ c");
        assert!(got[8].starts_with("44 ctrl+shift+"), "{}", got[8]);
        assert!(got[9].starts_with("123 shift+"), "{}", got[9]);
        assert_eq!(got[10], "49 cmd+  ", "Command-Space");
        Ok(())
    }

    /// Pinches in a small app that records the events it gets
    /// (`tests/key_receiver.swift`): Control is pressed, spreading the
    /// fingers arrives as Ctrl + scroll up, pinching as Ctrl + scroll down,
    /// and the lift releases Control. The events go to
    /// that process only. Needs Xcode's `swiftc` and the Accessibility
    /// permission for the terminal app. Run with:
    /// `cargo test -p ib-inject --lib pinch_reaches_an_app -- --ignored --nocapture`
    #[test]
    #[ignore = "posts scroll events to a helper app; needs swiftc and Accessibility"]
    fn pinch_reaches_an_app_as_ctrl_scroll() -> Result<(), Box<dyn std::error::Error>> {
        use ib_protocol::TouchPhase;
        use std::io::BufRead;
        let dir = std::env::temp_dir().join(format!("inkbridge-pinch-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let receiver = dir.join("key_receiver");
        let built = std::process::Command::new("swiftc")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/key_receiver.swift"
            ))
            .arg("-o")
            .arg(&receiver)
            .status()?;
        assert!(built.success(), "swiftc failed");
        let mut child = std::process::Command::new(&receiver)
            .arg("3")
            .stdout(std::process::Stdio::piped())
            .spawn()?;
        let mut lines = std::io::BufReader::new(child.stdout.take().unwrap()).lines();
        assert_eq!(lines.next().transpose()?.as_deref(), Some("ready"));

        let mut sink = MacPenSink::with_scale(1.0);
        sink.keys_to_process(i32::try_from(child.id())?);
        let fingers = |spread: f64, phase| {
            [0, 1].map(|id| TouchPoint {
                id,
                at: DesktopPoint {
                    x: 400.0 + f64::from(id) * spread,
                    y: 300.0,
                },
                phase,
            })
        };
        // Frames as far apart as a finger's: AppKit merges scrolls that
        // queue up, and the two below would add up to nothing.
        for (spread, phase) in [
            (100.0, TouchPhase::Down),
            (200.0, TouchPhase::Move),
            (100.0, TouchPhase::Move),
            (100.0, TouchPhase::Up),
        ] {
            sink.touch(&fingers(spread, phase))?;
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let got: Vec<String> = lines.map_while(Result::ok).collect();
        let _ = child.wait();
        println!("{got:#?}");
        assert_eq!(got.len(), 4, "{got:?}");
        assert_eq!(got[0], "flags ctrl+", "Control pressed first");
        assert!(got[1].starts_with("scroll ctrl+ "), "{}", got[1]);
        let dy = |line: &str| line.rsplit(' ').next().unwrap().parse::<f64>().unwrap();
        assert!(dy(&got[1]) > 0.0, "spread: zoom in");
        assert!(dy(&got[2]) < 0.0, "pinch: zoom out");
        assert_eq!(got[3], "flags -", "the lift releases Control");
        Ok(())
    }

    #[test]
    fn main_display_reports_pixels_and_a_sane_scale() {
        let (region, scale) = main_display();
        // Headless CI runners may have no display at all.
        if region.width > 0 {
            assert!(region.height > 0);
            assert!((1.0..=4.0).contains(&scale), "scale {scale}");
        }
    }

    /// Draws a short diagonal pressure stroke with the real pointer.
    /// Needs a desktop session and the Accessibility permission for the
    /// terminal app. Open a drawing app or `tools/pen-test/index.html`
    /// under the pointer first, then run:
    /// `cargo test -p ib-inject -- --ignored posts_a_pressure_stroke`
    #[test]
    #[ignore = "moves the real pointer; needs the Accessibility permission"]
    fn posts_a_pressure_stroke() {
        assert!(pen_access_granted(), "Accessibility permission");
        let mut sink = MacPenSink::new();
        let (region, _) = main_display();
        let (cx, cy) = (
            f64::from(region.width) / 2.0,
            f64::from(region.height) / 2.0,
        );
        for i in 0..=120u8 {
            let f = f64::from(i) / 120.0;
            let sample = PenSample {
                pressure: (1.0 - (2.0 * f - 1.0).abs()) as f32,
                tilt_x: 30.0,
                state: if i == 0 {
                    PenState::Hover
                } else {
                    PenState::Contact
                },
                ..PenSample::default()
            };
            let at = DesktopPoint {
                x: cx + (f - 0.5) * 600.0,
                y: cy + (f - 0.5) * 300.0,
            };
            sink.emit(&sample, at).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(4));
        }
        sink.release().unwrap();
    }
}

//! Pen and finger input, from the tablet's own events to the protocol, the
//! same on every client. A client hands over raw events in its view's
//! coordinates; this module maps them into the computer's picture, turns
//! the device's tilt convention into the protocol's, tracks the pen's
//! state (touching, hovering, away) and sends transitions reliably, and
//! turns fingers into touch for the computer: where it takes real touch and
//! no pen was near for a moment, every finger touches it directly;
//! otherwise two fingers become a gesture (or, where the computer has no
//! real touch, a scroll or a pinch). The clients keep only what is theirs:
//! reading events, the video surface and the UI.

use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use ib_protocol::TouchContact;

use crate::{Finger, FingerPhase, PenContact, Session, StylusSample};

/// A pen event as the tablet's OS reports it, in view coordinates.
#[derive(Debug, Clone, Copy, PartialEq, uniffi::Record)]
pub struct RawPen {
    /// The event time in microseconds (the tablet's own clock).
    pub t_us: u64,
    pub x: f32,
    pub y: f32,
    /// 0 to 1, after the client's device-specific curve, if any.
    pub pressure: f32,
    pub tilt: RawTilt,
    /// Barrel rotation in degrees, if the pen reports it (else 0).
    pub rotation: f32,
    pub contact: PenContact,
    pub eraser: bool,
    pub barrel_button: bool,
}

/// How the tablet's OS describes the pen's tilt (radians).
#[derive(Debug, Clone, Copy, PartialEq, uniffi::Enum)]
pub enum RawTilt {
    /// No tilt reported.
    None,
    /// Android: `tilt` from vertical, `orientation` the direction the top
    /// of the pen points (0 = up the screen, clockwise).
    Polar { tilt: f32, orientation: f32 },
    /// Apple: `altitude` from the screen's plane (π/2 upright), `azimuth`
    /// the direction the pen points (0 = right, towards the bottom).
    AltitudeAzimuth { altitude: f32, azimuth: f32 },
}

impl RawTilt {
    /// Degrees per axis, as Windows and the W3C Pointer Events spec: +x
    /// leans right, +y leans towards the user.
    pub fn degrees(self) -> (f32, f32) {
        match self {
            Self::None => (0.0, 0.0),
            Self::AltitudeAzimuth { altitude, azimuth } => {
                let t = crate::apple::pencil_tilt(altitude, azimuth);
                (t.x, t.y)
            }
            Self::Polar { tilt, orientation } => {
                let t = f64::from(tilt).min(1.5).tan(); // avoid tan(π/2)
                let o = f64::from(orientation);
                #[expect(clippy::cast_possible_truncation, reason = "degrees fit in f32")]
                (
                    (o.sin() * t).atan().to_degrees() as f32,
                    // Orientation 0 = the top points up the screen: leaning away (−y).
                    (-o.cos() * t).atan().to_degrees() as f32,
                )
            }
        }
    }
}

/// A finger on the screen, in view coordinates.
#[derive(Debug, Clone, Copy, PartialEq, uniffi::Record)]
pub struct RawFinger {
    pub id: u32,
    pub x: f32,
    pub y: f32,
}

/// Where the computer's picture is in the view: the region aspect-fitted
/// and centred. Pen positions are relative to it.
#[derive(Debug, Clone, Copy, PartialEq, Default, uniffi::Record)]
pub struct Area {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Area {
    fn fit(view: (f32, f32), aspect: f32) -> Self {
        let (w, h) = view;
        if w <= 0.0 || h <= 0.0 || aspect.is_nan() || aspect <= 0.0 {
            return Self::default();
        }
        if w / h > aspect {
            let aw = h * aspect;
            Self {
                x: (w - aw) / 2.0,
                y: 0.0,
                width: aw,
                height: h,
            }
        } else {
            let ah = w / aspect;
            Self {
                x: 0.0,
                y: (h - ah) / 2.0,
                width: w,
                height: ah,
            }
        }
    }

    fn normalise(&self, x: f32, y: f32) -> (f32, f32) {
        if self.width <= 0.0 || self.height <= 0.0 {
            return (0.0, 0.0);
        }
        (
            ((x - self.x) / self.width).clamp(0.0, 1.0),
            ((y - self.y) / self.height).clamp(0.0, 1.0),
        )
    }
}

/// Where the input goes: the session, or a recorder in tests.
pub(crate) trait Output: Send + Sync {
    fn pen(&self, samples: Vec<StylusSample>);
    fn transition(&self, sample: StylusSample);
    fn scroll(&self, x: f32, y: f32, dx: f32, dy: f32, t_us: u64, end: bool);
    fn touch(&self, fingers: Vec<Finger>);
}

impl Output for Session {
    fn pen(&self, samples: Vec<StylusSample>) {
        let _ = self.send_pen(samples);
    }
    fn transition(&self, sample: StylusSample) {
        let _ = self.send_transition(sample);
    }
    fn scroll(&self, x: f32, y: f32, dx: f32, dy: f32, t_us: u64, end: bool) {
        let _ = self.send_scroll(x, y, dx, dy, t_us, end);
    }
    fn touch(&self, fingers: Vec<Finger>) {
        let _ = self.send_touch(fingers);
    }
}

/// Movement before two fingers count as a gesture, as touchpad drivers do
/// (libinput): until then nothing is sent, so fingers merely resting (a
/// press-and-hold is a right click on a touchscreen) do nothing.
const GESTURE_SLOP_MM: f32 = 4.0;
/// How long after the pen leaves hover range it counts as away: it may be
/// touching down, which some OSes report as leaving hover first.
pub const PEN_AWAY_MS: u64 = 60;
/// A two-finger pan on a computer with real touch keeps the fingers' spread
/// and angle as they landed: fingers moving together drift apart and back
/// by several millimetres, which the computer would show as the picture
/// zooming in and out (maps) or turning (Krita) all the time. Spreading
/// further than this, or turning more than [`PAN_ESCAPE_DEG`], frees the
/// gesture (a pinch or a rotation after all).
const PAN_ESCAPE_MM: f32 = 12.0;
const PAN_ESCAPE_DEG: f32 = 20.0;

/// How long after the last pen event (leaving range, or any while it
/// hovers or touches) fingers touch the computer directly. While the pen
/// is in range, and sooner, a hand near it is probably resting while
/// writing.
const FINGER_TOUCH_AFTER_PEN_US: u64 = 1_000_000;

/// How the fingers of one touch, from the first finger down until every
/// finger is up, are taken. Decided once, when the first finger lands.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Fingers {
    /// No finger on the screen.
    Idle,
    /// Each finger touches the computer directly from the moment it lands.
    Direct,
    /// One finger does nothing; two make a gesture after the slop.
    Gestures,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Gesture {
    None,
    /// Two fingers down, not yet moved past the slop.
    Undecided,
    /// Sent as `Scroll` (the computer has no real touch).
    Pan,
    /// Sent as `Touch` frames: a pinch, or any gesture when the computer
    /// takes real touch (it pans, zooms and rotates by itself then).
    Touch,
}

/// The input state of one pad (no I/O: the output and time are given).
#[derive(Debug)]
pub(crate) struct Pad {
    view: (f32, f32),
    px_per_mm: f32,
    aspect: f32,
    area: Area,
    last: Option<StylusSample>,
    /// Counts pen event batches, so a delayed "away" is dropped if the
    /// pen came back.
    pen_events: u64,
    /// What the computer last heard reliably: contact, eraser, button.
    sent: Option<(PenContact, bool, bool)>,
    /// The computer injects real touch (`TouchGestures`).
    native_touch: bool,
    /// The user's switch for direct finger touch.
    finger_touch: bool,
    /// The computer's pen is on another tablet (`PenElsewhere`): a finger
    /// here that touched directly would take it away mid-hover.
    pen_elsewhere: bool,
    fingers: Fingers,
    /// Direct touch: the client's finger id in each protocol id's place,
    /// and where that finger last was.
    contacts: [Option<(u32, (f32, f32))>; TouchContact::MAX],
    /// Direct touch: fingers beyond the protocol's limit, until lifted.
    ignored: Vec<u32>,
    gesture: Gesture,
    ids: (u32, u32),
    start: [(f32, f32); 2],
    centroid: (f32, f32),
    frame: Vec<Finger>,
    /// A touch pan held rigid: half the vector from the first finger to the
    /// second as they landed (see [`PAN_ESCAPE_MM`]).
    rigid: Option<(f32, f32)>,
}

impl Pad {
    pub(crate) fn new() -> Self {
        Self {
            view: (0.0, 0.0),
            px_per_mm: 10.0,
            aspect: 16.0 / 9.0,
            area: Area::default(),
            last: None,
            pen_events: 0,
            sent: None,
            native_touch: false,
            finger_touch: true,
            pen_elsewhere: false,
            fingers: Fingers::Idle,
            contacts: [None; TouchContact::MAX],
            ignored: Vec::new(),
            gesture: Gesture::None,
            ids: (0, 0),
            start: [(0.0, 0.0); 2],
            centroid: (0.0, 0.0),
            frame: Vec::new(),
            rigid: None,
        }
    }

    pub(crate) fn set_view(&mut self, width: f32, height: f32, px_per_mm: f32) {
        self.view = (width, height);
        if px_per_mm > 0.0 {
            self.px_per_mm = px_per_mm;
        }
        self.area = Area::fit(self.view, self.aspect);
    }

    /// Whether the computer takes fingers as plain touch. A gesture in
    /// progress keeps its kind, but a direct touch ends without a click
    /// when the computer stops taking plain touch (it lost the picture):
    /// its moves would otherwise reach a computer that maps fingers at the
    /// pen cursor, without their `Down`.
    pub(crate) fn set_native_touch(&mut self, native: bool, out: &dyn Output) {
        self.native_touch = native;
        if !native {
            self.pen_wins(out);
        }
    }

    /// The user's switch for direct finger touch; turning it off cancels a
    /// direct touch in progress.
    pub(crate) fn set_finger_touch(&mut self, on: bool, out: &dyn Output) {
        self.finger_touch = on;
        if !on {
            self.pen_wins(out);
        }
    }

    /// Whether the computer's pen is on another tablet. Counts as a pen
    /// around when a touch starts: its fingers keep the two-finger rules,
    /// so one stray finger here doesn't take the pen from that tablet. As
    /// with this tablet's own pen, the pen wins: a direct touch in progress
    /// ends without a click.
    pub(crate) fn set_pen_elsewhere(&mut self, elsewhere: bool, out: &dyn Output) {
        self.pen_elsewhere = elsewhere;
        if elsewhere {
            self.pen_wins(out);
        }
    }

    /// The computer's region size; changes the area when its shape changes.
    pub(crate) fn set_region(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        #[expect(clippy::cast_precision_loss, reason = "screen sizes are small")]
        let aspect = width as f32 / height as f32;
        if (aspect - self.aspect).abs() > f32::EPSILON {
            self.aspect = aspect;
            self.area = Area::fit(self.view, aspect);
        }
    }

    pub(crate) fn area(&self) -> Area {
        self.area
    }

    fn sample(&self, e: &RawPen) -> StylusSample {
        let (x, y) = self.area.normalise(e.x, e.y);
        let (tilt_x, tilt_y) = e.tilt.degrees();
        let in_contact = e.contact == PenContact::Contact;
        StylusSample {
            t_us: e.t_us,
            x,
            y,
            pressure: if in_contact {
                e.pressure.clamp(0.0, 1.0)
            } else {
                0.0
            },
            tilt_x,
            tilt_y,
            rotation: e.rotation,
            contact: e.contact,
            eraser: e.eraser,
            barrel_button: e.barrel_button,
        }
    }

    /// One batch of pen events (from one OS input event).
    pub(crate) fn pen(&mut self, events: &[RawPen], out: &dyn Output) {
        self.pen_events = self.pen_events.wrapping_add(1);
        if events.is_empty() {
            return;
        }
        if self.fingers == Fingers::Direct {
            // The pen wins: even its hover ends a direct touch.
            self.pen_wins(out);
        } else if events.iter().any(|e| e.contact == PenContact::Contact) {
            // The pen wins over resting fingers.
            self.end_gesture(FingerPhase::Cancel, events[0].t_us, out);
        }
        let samples: Vec<StylusSample> = events.iter().map(|e| self.sample(e)).collect();
        out.pen(samples.clone());
        let last = *samples.last().expect("not empty");
        self.last = Some(last);
        let state = (last.contact, last.eraser, last.barrel_button);
        if self.sent != Some(state) {
            // Contact, tool and button changes also go reliably.
            out.transition(last);
            self.sent = Some(state);
        }
    }

    /// Taken when the pen leaves hover range, or lifts without hover
    /// following yet; passed to [`Self::away_unless_back`] once
    /// [`PEN_AWAY_MS`] have passed.
    pub(crate) fn away_asked(&self) -> u64 {
        self.pen_events
    }

    /// The pen has left, unless a pen event came since `asked`
    /// ([`Self::away_asked`]).
    pub(crate) fn away_unless_back(&mut self, asked: u64, out: &dyn Output) {
        if self.pen_events == asked {
            self.away(out);
        }
    }

    /// The pen has left: out of range at the last position.
    pub(crate) fn away(&mut self, out: &dyn Output) {
        let Some(mut s) = self.last else { return };
        if s.contact == PenContact::OutOfRange {
            return;
        }
        s.contact = PenContact::OutOfRange;
        s.pressure = 0.0;
        s.t_us += 1;
        self.pen_wins(out);
        self.pen_sample(s, out);
    }

    fn pen_sample(&mut self, s: StylusSample, out: &dyn Output) {
        out.pen(vec![s]);
        self.last = Some(s);
        let state = (s.contact, s.eraser, s.barrel_button);
        if self.sent != Some(state) {
            out.transition(s);
            self.sent = Some(state);
        }
    }

    fn finger(&self, id: u8, at: (f32, f32), phase: FingerPhase) -> Finger {
        let (x, y) = self.area.normalise(at.0, at.1);
        Finger { id, x, y, phase }
    }

    /// The fingers touching the screen now (after this event); a lifted
    /// finger is simply no longer in the list.
    pub(crate) fn fingers(&mut self, touching: &[RawFinger], t_us: u64, out: &dyn Output) {
        if self.fingers == Fingers::Idle && !touching.is_empty() {
            let pen_near = self.last.is_some_and(|s| {
                s.contact != PenContact::OutOfRange
                    || t_us.saturating_sub(s.t_us) < FINGER_TOUCH_AFTER_PEN_US
            });
            self.fingers =
                if self.finger_touch && self.native_touch && !pen_near && !self.pen_elsewhere {
                    Fingers::Direct
                } else {
                    Fingers::Gestures
                };
        }
        match self.fingers {
            Fingers::Direct => self.direct(touching, out),
            Fingers::Gestures | Fingers::Idle => self.gesture_fingers(touching, t_us, out),
        }
        if touching.is_empty() {
            self.fingers = Fingers::Idle;
        }
    }

    /// Whether the fingers down now touch the computer directly.
    pub(crate) fn is_direct(&self) -> bool {
        self.fingers == Fingers::Direct
    }

    /// Direct touch: every finger goes as a contact from the moment it
    /// lands, with a protocol id it keeps until lifted. Each frame holds
    /// every finger down, as the computer's touch injection wants.
    fn direct(&mut self, touching: &[RawFinger], out: &dyn Output) {
        let mut frame = Vec::new();
        let mut lifted = Vec::new();
        for (id, contact) in (0u8..).zip(self.contacts.iter_mut()) {
            let Some((client_id, at)) = contact else {
                continue;
            };
            if let Some(f) = touching.iter().find(|f| f.id == *client_id) {
                *at = (f.x, f.y);
                frame.push((id, *at, FingerPhase::Move));
            } else {
                frame.push((id, *at, FingerPhase::Up));
                lifted.push(id);
            }
        }
        self.ignored
            .retain(|id| touching.iter().any(|f| f.id == *id));
        for f in touching {
            let known = self.ignored.contains(&f.id)
                || self.contacts.iter().flatten().any(|(id, _)| *id == f.id);
            if known {
                continue;
            }
            // A free id; one lifted in this frame is still in it.
            let free = (0u8..)
                .zip(self.contacts.iter_mut())
                .find(|(id, c)| c.is_none() && !lifted.contains(id));
            if let Some((id, contact)) = free {
                *contact = Some((f.id, (f.x, f.y)));
                frame.push((id, (f.x, f.y), FingerPhase::Down));
            } else {
                self.ignored.push(f.id);
            }
        }
        for id in lifted {
            self.contacts[usize::from(id)] = None;
        }
        if frame.is_empty() {
            return;
        }
        frame.sort_by_key(|&(id, ..)| id);
        out.touch(
            frame
                .into_iter()
                .map(|(id, at, phase)| self.finger(id, at, phase))
                .collect(),
        );
    }

    /// Ends a direct touch without a click: every contact is cancelled and
    /// the fingers still down follow the two-finger rules.
    fn pen_wins(&mut self, out: &dyn Output) {
        if self.fingers == Fingers::Direct {
            self.cancel_direct(out);
            self.fingers = Fingers::Gestures;
        }
    }

    fn cancel_direct(&mut self, out: &dyn Output) {
        let frame: Vec<Finger> = (0u8..)
            .zip(self.contacts)
            .filter_map(|(id, c)| c.map(|(_, at)| self.finger(id, at, FingerPhase::Cancel)))
            .collect();
        self.contacts = [None; TouchContact::MAX];
        self.ignored.clear();
        if !frame.is_empty() {
            out.touch(frame);
        }
    }

    /// The two-finger rules: one finger does nothing, two make a gesture once
    /// they have moved past the slop.
    fn gesture_fingers(&mut self, touching: &[RawFinger], t_us: u64, out: &dyn Output) {
        if self.gesture == Gesture::None {
            if let [a, b, ..] = touching {
                self.ids = (a.id, b.id);
                self.start = [(a.x, a.y), (b.x, b.y)];
                self.gesture = Gesture::Undecided;
            }
            return;
        }
        let find = |id| touching.iter().find(|f| f.id == id);
        let (Some(first), Some(second)) = (find(self.ids.0), find(self.ids.1)) else {
            self.end_gesture(FingerPhase::Up, t_us, out);
            return;
        };
        let (a, b) = ((first.x, first.y), (second.x, second.y));
        let [sa, sb] = self.start;
        if self.gesture == Gesture::Undecided {
            let translation = f32::hypot(
                (a.0 + b.0 - sa.0 - sb.0) / 2.0,
                (a.1 + b.1 - sa.1 - sb.1) / 2.0,
            );
            let spread =
                (f32::hypot(b.0 - a.0, b.1 - a.1) - f32::hypot(sb.0 - sa.0, sb.1 - sa.1)).abs();
            if translation.max(spread) < GESTURE_SLOP_MM * self.px_per_mm {
                return;
            }
            if self.native_touch || spread > translation {
                self.gesture = Gesture::Touch;
                self.rigid =
                    (spread <= translation).then_some(((sb.0 - sa.0) / 2.0, (sb.1 - sa.1) / 2.0));
                let frame = vec![
                    self.finger(0, sa, FingerPhase::Down),
                    self.finger(1, sb, FingerPhase::Down),
                ];
                out.touch(frame.clone());
                self.frame = frame;
            } else {
                self.gesture = Gesture::Pan;
                // Scrolling starts from where the fingers first touched.
                self.centroid = (f32::midpoint(sa.0, sb.0), f32::midpoint(sa.1, sb.1));
            }
        }
        match self.gesture {
            Gesture::Pan => {
                let mid = (f32::midpoint(a.0, b.0), f32::midpoint(a.1, b.1));
                let (nx, ny) = self.area.normalise(mid.0, mid.1);
                if self.area.width > 0.0 {
                    out.scroll(
                        nx,
                        ny,
                        (mid.0 - self.centroid.0) / self.area.width,
                        (mid.1 - self.centroid.1) / self.area.height,
                        t_us,
                        false,
                    );
                }
                self.centroid = mid;
            }
            Gesture::Touch => {
                let (a, b) = self.held(a, b);
                let frame = vec![
                    self.finger(0, a, FingerPhase::Move),
                    self.finger(1, b, FingerPhase::Move),
                ];
                out.touch(frame.clone());
                self.frame = frame;
            }
            Gesture::None | Gesture::Undecided => {}
        }
    }

    /// The OS took the fingers away (a pen came, a system gesture): the
    /// next finger starts a new touch.
    pub(crate) fn cancel_fingers(&mut self, t_us: u64, out: &dyn Output) {
        if self.fingers == Fingers::Direct {
            self.cancel_direct(out);
        }
        self.end_gesture(FingerPhase::Cancel, t_us, out);
        self.fingers = Fingers::Idle;
    }

    /// The OS took one finger away (a rejected palm): its contact is
    /// cancelled, without a click, and the other fingers go on. A
    /// two-finger gesture it was part of is cancelled as a whole.
    pub(crate) fn finger_cancelled(&mut self, id: u32, t_us: u64, out: &dyn Output) {
        match self.fingers {
            Fingers::Direct => self.cancel_contact(id, out),
            Fingers::Gestures
                if self.gesture != Gesture::None && (self.ids.0 == id || self.ids.1 == id) =>
            {
                self.end_gesture(FingerPhase::Cancel, t_us, out);
            }
            Fingers::Gestures | Fingers::Idle => {}
        }
    }

    /// Direct touch: one contact cancelled, every other finger down in the
    /// same frame. The finger stays out until the client stops listing it.
    fn cancel_contact(&mut self, client_id: u32, out: &dyn Output) {
        let Some(slot) = self
            .contacts
            .iter()
            .position(|c| c.is_some_and(|(id, _)| id == client_id))
        else {
            return;
        };
        let frame = (0u8..)
            .zip(self.contacts)
            .filter_map(|(id, c)| {
                c.map(|(cid, at)| {
                    let phase = if cid == client_id {
                        FingerPhase::Cancel
                    } else {
                        FingerPhase::Move
                    };
                    self.finger(id, at, phase)
                })
            })
            .collect();
        self.contacts[slot] = None;
        self.ignored.push(client_id);
        out.touch(frame);
    }

    fn end_gesture(&mut self, phase: FingerPhase, t_us: u64, out: &dyn Output) {
        match self.gesture {
            // A lift lets the computer coast (inertia); the pen stops it.
            Gesture::Pan => {
                let (x, y) = self.area.normalise(self.centroid.0, self.centroid.1);
                out.scroll(x, y, 0.0, 0.0, t_us, true);
            }
            Gesture::Touch => {
                let frame = self.frame.iter().map(|f| Finger { phase, ..*f }).collect();
                out.touch(frame);
            }
            Gesture::None | Gesture::Undecided => {}
        }
        self.gesture = Gesture::None;
        self.frame.clear();
        self.rigid = None;
    }

    /// Where the fingers are sent: during a rigid pan, as they landed moved
    /// by their midpoint, until they spread or turn past the escape.
    fn held(&mut self, a: (f32, f32), b: (f32, f32)) -> ((f32, f32), (f32, f32)) {
        let Some(half) = self.rigid else {
            return (a, b);
        };
        let now = (b.0 - a.0, b.1 - a.1);
        let then = (2.0 * half.0, 2.0 * half.1);
        let spread = (f32::hypot(now.0, now.1) - f32::hypot(then.0, then.1)).abs();
        let turn = (now.1.atan2(now.0) - then.1.atan2(then.0)).to_degrees();
        let turn = (turn + 180.0).rem_euclid(360.0) - 180.0;
        if spread > PAN_ESCAPE_MM * self.px_per_mm || turn.abs() > PAN_ESCAPE_DEG {
            self.rigid = None;
            return (a, b);
        }
        let mid = (f32::midpoint(a.0, b.0), f32::midpoint(a.1, b.1));
        (
            (mid.0 - half.0, mid.1 - half.1),
            (mid.0 + half.0, mid.1 + half.1),
        )
    }
}

/// The pen and fingers of one pad, sent to `session`. Call from the UI
/// thread; nothing here blocks.
///
/// Holds the session weakly: the app's own handle decides when it goes
/// (with its socket, which a cable listener must free for the next one),
/// not this object, which an app may free only when it is collected.
/// Input after the session went is dropped.
#[derive(uniffi::Object)]
pub struct PenInput {
    session: Weak<Session>,
    pad: Arc<Mutex<Pad>>,
}

impl std::fmt::Debug for PenInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PenInput")
    }
}

#[uniffi::export]
impl PenInput {
    #[uniffi::constructor]
    pub fn new(session: Arc<Session>) -> Arc<Self> {
        Arc::new(Self {
            session: Arc::downgrade(&session),
            pad: Arc::new(Mutex::new(Pad::new())),
        })
    }

    /// The view's size (any unit, the same as the events') and how many of
    /// those units make a millimetre (for gesture thresholds).
    pub fn set_view(&self, width: f32, height: f32, units_per_mm: f32) {
        self.with(|p| p.set_view(width, height, units_per_mm));
    }

    /// Where the computer's picture goes in the view; follows the region.
    pub fn area(&self) -> Area {
        self.with(|p| p.area())
    }

    /// Pen events of one OS event, oldest first (coalesced samples too).
    pub fn pen(&self, events: Vec<RawPen>) {
        let Some(session) = self.session.upgrade() else {
            return;
        };
        self.with(|p| p.pen(&events, &*session));
    }

    /// The pen left hover range, lifted off the screen (a pen with hover
    /// reports it soon after; one without reports nothing more), or the OS
    /// stopped reporting it: unless it comes back within [`PEN_AWAY_MS`],
    /// the computer and the finger rules hear it left.
    pub fn pen_away(&self) {
        let asked = self.with(|p| p.away_asked());
        let Some(session) = self.session.upgrade() else {
            return;
        };
        let (pad, weak) = (self.pad.clone(), self.session.clone());
        session.spawn(async move {
            tokio::time::sleep(Duration::from_millis(PEN_AWAY_MS)).await;
            if let Some(session) = weak.upgrade()
                && let Ok(mut p) = pad.lock()
            {
                p.away_unless_back(asked, &*session);
            }
        });
    }

    /// The fingers touching now (lifted ones left out), at `t_us`.
    pub fn fingers(&self, touching: Vec<RawFinger>, t_us: u64) {
        let Some(session) = self.session.upgrade() else {
            return;
        };
        self.with(|p| p.fingers(&touching, t_us, &*session));
    }

    /// Whether the fingers down now touch the computer directly (decided
    /// when the first finger landed). Android asks once a finger lands and
    /// lifts its 60 Hz batching only for a direct touch: a palm resting
    /// while writing keeps the batching, so its moves don't crowd the pen.
    pub fn touching_directly(&self) -> bool {
        self.with(|p| p.is_direct())
    }

    /// The OS cancelled the fingers' touches.
    pub fn fingers_cancelled(&self, t_us: u64) {
        let Some(session) = self.session.upgrade() else {
            return;
        };
        self.with(|p| p.cancel_fingers(t_us, &*session));
    }

    /// The OS cancelled one finger's touch (a rejected palm: Android's
    /// `FLAG_CANCELED` on a pointer going up, a cancelled `UITouch`); the
    /// other fingers go on. Follow with [`Self::fingers`] for the fingers
    /// still touching.
    pub fn finger_cancelled(&self, id: u32, t_us: u64) {
        let Some(session) = self.session.upgrade() else {
            return;
        };
        self.with(|p| p.finger_cancelled(id, t_us, &*session));
    }

    /// The user's switch ([`crate::Client::finger_touch`]): where the
    /// computer takes real touch and no pen was near for a second, a finger
    /// touches the computer directly. On unless turned off; off cancels a
    /// touch in progress.
    pub fn set_finger_touch(&self, on: bool) {
        let Some(session) = self.session.upgrade() else {
            return;
        };
        self.with(|p| p.set_finger_touch(on, &*session));
    }
}

impl PenInput {
    fn with<T>(&self, f: impl FnOnce(&mut Pad) -> T) -> T {
        let mut pad = self
            .pad
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(session) = self.session.upgrade() {
            let host = session.host();
            pad.set_region(host.region_width, host.region_height);
            pad.set_native_touch(session.native_touch(), &*session);
            pad.set_pen_elsewhere(session.pen_elsewhere(), &*session);
        }
        f(&mut pad)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Recorder {
        pen: Mutex<Vec<StylusSample>>,
        transitions: Mutex<Vec<PenContact>>,
        scrolls: Mutex<Vec<(f32, f32, bool)>>,
        touches: Mutex<Vec<Vec<Finger>>>,
    }

    impl Output for Recorder {
        fn pen(&self, samples: Vec<StylusSample>) {
            self.pen.lock().unwrap().extend(samples);
        }
        fn transition(&self, s: StylusSample) {
            self.transitions.lock().unwrap().push(s.contact);
        }
        fn scroll(&self, _x: f32, _y: f32, dx: f32, dy: f32, _t: u64, end: bool) {
            self.scrolls.lock().unwrap().push((dx, dy, end));
        }
        fn touch(&self, fingers: Vec<Finger>) {
            self.touches.lock().unwrap().push(fingers);
        }
    }

    fn pen_at(x: f32, y: f32, contact: PenContact) -> RawPen {
        RawPen {
            t_us: 1,
            x,
            y,
            pressure: 0.6,
            tilt: RawTilt::None,
            rotation: 0.0,
            contact,
            eraser: false,
            barrel_button: false,
        }
    }

    /// A 1000x1000 view showing a 16:9 region: letterboxed top and bottom.
    fn pad() -> Pad {
        let mut p = Pad::new();
        p.set_view(1000.0, 1000.0, 10.0);
        p.set_region(1600, 900);
        p
    }

    #[test]
    fn the_picture_is_fitted_and_centred_and_the_pen_is_relative_to_it() {
        let p = pad();
        assert_eq!(
            p.area(),
            Area {
                x: 0.0,
                y: 218.75,
                width: 1000.0,
                height: 562.5
            }
        );
        let s = p.sample(&pen_at(500.0, 218.75, PenContact::Contact));
        assert!((s.x - 0.5).abs() < 1e-6 && s.y.abs() < 1e-6, "{s:?}");
        // Outside the picture: on its edge.
        assert!(p.sample(&pen_at(500.0, 0.0, PenContact::Contact)).y.abs() < 1e-6);
    }

    #[test]
    fn contact_changes_go_reliably_once_and_moves_only_as_samples() {
        let (mut p, out) = (pad(), Recorder::default());
        p.pen(&[pen_at(10.0, 300.0, PenContact::Hover)], &out);
        p.pen(&[pen_at(10.0, 300.0, PenContact::Contact)], &out);
        p.pen(
            &[
                pen_at(20.0, 300.0, PenContact::Contact),
                pen_at(30.0, 300.0, PenContact::Contact),
            ],
            &out,
        );
        p.pen(&[pen_at(30.0, 300.0, PenContact::Hover)], &out);
        p.away(&out);
        assert_eq!(
            *out.transitions.lock().unwrap(),
            [
                PenContact::Hover,
                PenContact::Contact,
                PenContact::Hover,
                PenContact::OutOfRange
            ]
        );
        let pen = out.pen.lock().unwrap();
        assert_eq!(pen.len(), 6);
        assert!(pen[4].pressure == 0.0 && pen[5].contact == PenContact::OutOfRange);
    }

    #[test]
    fn both_tilt_conventions_give_the_same_lean() {
        use std::f32::consts::FRAC_PI_4;
        // Leaning 45° towards the right, both ways of saying it.
        let android = RawTilt::Polar {
            tilt: FRAC_PI_4,
            orientation: std::f32::consts::FRAC_PI_2,
        }
        .degrees();
        let apple = RawTilt::AltitudeAzimuth {
            altitude: FRAC_PI_4,
            azimuth: 0.0,
        }
        .degrees();
        assert!(
            (android.0 - 45.0).abs() < 0.01 && android.1.abs() < 0.01,
            "{android:?}"
        );
        assert!(
            (apple.0 - 45.0).abs() < 0.01 && apple.1.abs() < 0.01,
            "{apple:?}"
        );
    }

    fn two(a: (f32, f32), b: (f32, f32)) -> Vec<RawFinger> {
        vec![
            RawFinger {
                id: 7,
                x: a.0,
                y: a.1,
            },
            RawFinger {
                id: 9,
                x: b.0,
                y: b.1,
            },
        ]
    }

    #[test]
    fn two_fingers_moving_together_scroll_after_the_slop() {
        let (mut p, out) = (pad(), Recorder::default());
        p.fingers(&two((100.0, 400.0), (200.0, 400.0)), 0, &out);
        // Under 4 mm (40 units): nothing yet.
        p.fingers(&two((100.0, 430.0), (200.0, 430.0)), 1, &out);
        assert!(out.scrolls.lock().unwrap().is_empty());
        p.fingers(&two((100.0, 460.0), (200.0, 460.0)), 2, &out);
        p.fingers(
            &[RawFinger {
                id: 7,
                x: 100.0,
                y: 460.0,
            }],
            3,
            &out,
        );
        let scrolls = out.scrolls.lock().unwrap();
        assert_eq!(scrolls.len(), 2);
        assert!((scrolls[0].1 - 60.0 / 562.5).abs() < 1e-5, "{scrolls:?}");
        assert!(scrolls[1].2, "lifting ends the scroll");
        assert!(out.touches.lock().unwrap().is_empty());
    }

    #[test]
    fn fingers_spreading_apart_pinch_and_a_pen_cancels_it() {
        let (mut p, out) = (pad(), Recorder::default());
        p.fingers(&two((400.0, 500.0), (600.0, 500.0)), 0, &out);
        p.fingers(&two((350.0, 500.0), (650.0, 500.0)), 1, &out);
        p.pen(&[pen_at(10.0, 300.0, PenContact::Contact)], &out);
        let touches = out.touches.lock().unwrap();
        let phases: Vec<FingerPhase> = touches.iter().map(|f| f[0].phase).collect();
        assert_eq!(
            phases,
            [FingerPhase::Down, FingerPhase::Move, FingerPhase::Cancel]
        );
        assert!(out.scrolls.lock().unwrap().is_empty());
    }

    /// With the pen near, a computer with real touch gets every two-finger
    /// gesture as touch, from where the fingers first landed, and never a
    /// scroll: it pans, zooms and rotates by itself, also all at once.
    #[test]
    fn with_native_touch_two_fingers_moving_together_are_touch() {
        let (mut p, out) = (pad(), Recorder::default());
        p.set_native_touch(true, &out);
        p.pen(&[pen_at(10.0, 300.0, PenContact::Hover)], &out);
        p.fingers(&two((100.0, 400.0), (200.0, 400.0)), 0, &out);
        p.fingers(&two((100.0, 410.0), (200.0, 410.0)), 1, &out);
        assert!(out.touches.lock().unwrap().is_empty(), "within the slop");
        p.fingers(&two((100.0, 460.0), (200.0, 460.0)), 2, &out);
        p.fingers(&two((90.0, 500.0), (230.0, 500.0)), 3, &out);
        p.fingers(&[], 4, &out);
        let touches = out.touches.lock().unwrap();
        let phases: Vec<FingerPhase> = touches.iter().map(|f| f[0].phase).collect();
        assert_eq!(
            phases,
            [
                FingerPhase::Down,
                FingerPhase::Move,
                FingerPhase::Move,
                FingerPhase::Up
            ]
        );
        let (down, last_move) = (touches[0][0], touches[2][0]);
        assert!(down.y < last_move.y, "the fingers moved down: {touches:?}");
        assert!(out.scrolls.lock().unwrap().is_empty());
    }

    /// A pan with real touch keeps the fingers' spread and angle, so the
    /// computer doesn't zoom or turn with their wobble; a clear spread
    /// frees it, and it zooms.
    #[test]
    fn a_touch_pan_holds_the_spread_until_the_fingers_clearly_spread() {
        let (mut p, out) = (pad(), Recorder::default());
        p.set_native_touch(true, &out);
        // The pen near: two fingers follow the two-finger rules.
        p.pen(&[pen_at(10.0, 300.0, PenContact::Hover)], &out);
        p.fingers(&two((100.0, 400.0), (200.0, 400.0)), 0, &out);
        // Down 60 units (6 mm) with a 30-unit wobble and a slight turn.
        p.fingers(&two((90.0, 460.0), (220.0, 470.0)), 1, &out);
        p.fingers(&two((110.0, 500.0), (190.0, 495.0)), 2, &out);
        let held: Vec<Vec<Finger>> = out.touches.lock().unwrap().clone();
        let gap = |f: &[Finger]| f32::hypot(f[1].x - f[0].x, f[1].y - f[0].y);
        let landed = gap(&held[0]);
        for f in &held {
            assert!((gap(f) - landed).abs() < 1e-5, "spread held: {held:?}");
            assert!((f[1].y - f[0].y).abs() < 1e-5, "angle held: {held:?}");
        }
        assert!(held[2][0].y > held[0][0].y, "the midpoint moved down");

        // 150 units (15 mm) wider: a pinch after all.
        p.fingers(&two((50.0, 500.0), (300.0, 500.0)), 3, &out);
        let touches = out.touches.lock().unwrap();
        assert!(gap(&touches[3]) > landed * 2.0, "{touches:?}");
    }

    /// Fingers by client id, in view coordinates.
    fn at(fingers: &[(u32, f32, f32)]) -> Vec<RawFinger> {
        fingers
            .iter()
            .map(|&(id, x, y)| RawFinger { id, x, y })
            .collect()
    }

    /// Each frame sent as (protocol id, phase) pairs.
    fn frames(out: &Recorder) -> Vec<Vec<(u8, FingerPhase)>> {
        out.touches
            .lock()
            .unwrap()
            .iter()
            .map(|f| f.iter().map(|c| (c.id, c.phase)).collect())
            .collect()
    }

    /// A pad on a computer with real touch, the pen gone out of range at
    /// 2 µs.
    fn touch_pad(out: &Recorder) -> Pad {
        let mut p = pad();
        p.set_native_touch(true, out);
        p.pen(&[pen_at(10.0, 300.0, PenContact::Hover)], out);
        p.away(out);
        p
    }

    const LATER: u64 = 1_500_000;

    #[test]
    fn with_no_pen_for_a_second_one_finger_taps_the_computer() {
        let out = Recorder::default();
        let mut p = touch_pad(&out);
        p.fingers(&at(&[(3, 500.0, 500.0)]), LATER, &out);
        p.fingers(&[], LATER + 50_000, &out);
        assert_eq!(
            frames(&out),
            [[(0, FingerPhase::Down)], [(0, FingerPhase::Up)]]
        );
        let touches = out.touches.lock().unwrap();
        let down = touches[0][0];
        assert!((down.x - 0.5).abs() < 1e-6, "where the finger is: {down:?}");
        assert!(out.scrolls.lock().unwrap().is_empty());
    }

    #[test]
    fn before_any_pen_one_finger_touches_and_moves_at_once() {
        let (mut p, out) = (pad(), Recorder::default());
        p.set_native_touch(true, &out);
        p.fingers(&at(&[(3, 500.0, 500.0)]), 10, &out);
        // Well within the gesture slop: still a move.
        p.fingers(&at(&[(3, 501.0, 500.0)]), 20, &out);
        p.fingers(&[], 30, &out);
        assert_eq!(
            frames(&out),
            [
                [(0, FingerPhase::Down)],
                [(0, FingerPhase::Move)],
                [(0, FingerPhase::Up)]
            ]
        );
    }

    #[test]
    fn a_finger_soon_after_the_pen_does_nothing() {
        let out = Recorder::default();
        let mut p = touch_pad(&out);
        p.fingers(&at(&[(3, 500.0, 500.0)]), 900_000, &out);
        p.fingers(&at(&[(3, 600.0, 500.0)]), LATER, &out);
        p.fingers(&[], LATER + 10, &out);
        assert!(frames(&out).is_empty(), "the pen was near");
    }

    /// The pen counts as near while it hovers or touches, however long it
    /// stays still: a hand resting beside it is not a touch.
    #[test]
    fn a_pen_in_range_keeps_one_finger_off_however_long_it_rests() {
        for contact in [PenContact::Hover, PenContact::Contact] {
            let (mut p, out) = (pad(), Recorder::default());
            p.set_native_touch(true, &out);
            p.pen(&[pen_at(10.0, 300.0, contact)], &out);
            p.fingers(&at(&[(3, 500.0, 500.0)]), 60_000_000, &out);
            p.fingers(&[], 60_000_010, &out);
            assert!(frames(&out).is_empty(), "the pen is {contact:?}");
        }
    }

    /// A pen lifted off the screen: hover, as the apps report it.
    fn lift(p: &mut Pad, t_us: u64, out: &Recorder) {
        p.pen(
            &[RawPen {
                t_us,
                ..pen_at(10.0, 300.0, PenContact::Contact)
            }],
            out,
        );
        p.pen(
            &[RawPen {
                t_us,
                ..pen_at(10.0, 300.0, PenContact::Hover)
            }],
            out,
        );
    }

    /// The apps ask for "away" at every lift: a pen that hovers within the
    /// grace stays in range.
    #[test]
    fn a_lift_followed_by_hover_within_the_grace_keeps_the_pen_around() {
        let (mut p, out) = (pad(), Recorder::default());
        p.set_native_touch(true, &out);
        lift(&mut p, 1_000_000, &out);
        let asked = p.away_asked();
        let hover = RawPen {
            t_us: 1_020_000,
            ..pen_at(12.0, 300.0, PenContact::Hover)
        };
        p.pen(&[hover], &out);
        p.away_unless_back(asked, &out);
        p.fingers(&at(&[(3, 500.0, 500.0)]), 9_000_000, &out);
        p.fingers(&[], 9_000_010, &out);
        assert!(frames(&out).is_empty(), "the pen still hovers");
    }

    /// A pen that never hovers reports nothing after its lift: once the
    /// grace has passed it is out of range, and a second later fingers touch.
    #[test]
    fn a_lift_with_nothing_after_it_lets_one_finger_touch_a_second_later() {
        let (mut p, out) = (pad(), Recorder::default());
        p.set_native_touch(true, &out);
        lift(&mut p, 1_000_000, &out);
        let asked = p.away_asked();
        p.away_unless_back(asked, &out);
        p.fingers(&at(&[(3, 500.0, 500.0)]), 1_500_000, &out);
        p.fingers(&[], 1_500_010, &out);
        assert!(frames(&out).is_empty(), "the pen just left");
        p.fingers(&at(&[(3, 500.0, 500.0)]), 2_100_000, &out);
        p.fingers(&[], 2_100_010, &out);
        assert_eq!(
            frames(&out),
            [[(0, FingerPhase::Down)], [(0, FingerPhase::Up)]]
        );
    }

    /// Out of range, the pen still counts as near for a second.
    #[test]
    fn the_second_counts_from_the_pen_leaving_range() {
        let (mut p, out) = (pad(), Recorder::default());
        p.set_native_touch(true, &out);
        p.pen(&[pen_at(10.0, 300.0, PenContact::Hover)], &out);
        let left = RawPen {
            t_us: 5_000_000,
            ..pen_at(10.0, 300.0, PenContact::OutOfRange)
        };
        p.pen(&[left], &out);
        p.fingers(&at(&[(3, 500.0, 500.0)]), 5_900_000, &out);
        p.fingers(&[], 5_900_010, &out);
        assert!(frames(&out).is_empty(), "the pen just left");
        p.fingers(&at(&[(3, 500.0, 500.0)]), 6_100_000, &out);
        p.fingers(&[], 6_100_010, &out);
        assert_eq!(
            frames(&out),
            [[(0, FingerPhase::Down)], [(0, FingerPhase::Up)]]
        );
    }

    /// The apps can ask whether the touch is direct, from its first finger
    /// until every finger is up (and not near the pen).
    #[test]
    fn the_pad_says_whether_the_touch_is_direct() {
        let out = Recorder::default();
        let mut p = touch_pad(&out);
        assert!(!p.is_direct(), "no finger yet");
        p.fingers(&at(&[(3, 500.0, 500.0)]), LATER, &out);
        assert!(p.is_direct());
        p.fingers(&[], LATER + 10, &out);
        assert!(!p.is_direct(), "every finger is up");

        p.pen(&[pen_at(10.0, 300.0, PenContact::Hover)], &out);
        p.fingers(&at(&[(3, 500.0, 500.0)]), LATER + 20, &out);
        assert!(!p.is_direct(), "a palm beside the pen");
    }

    #[test]
    fn with_finger_touch_off_fingers_keep_the_two_finger_rules() {
        let out = Recorder::default();
        let mut p = touch_pad(&out);
        p.set_finger_touch(false, &out);
        p.fingers(&at(&[(3, 500.0, 500.0)]), LATER, &out);
        p.fingers(&[], LATER + 10, &out);
        assert!(frames(&out).is_empty(), "one finger does nothing");
        p.fingers(&two((100.0, 400.0), (200.0, 400.0)), LATER + 20, &out);
        p.fingers(&two((100.0, 410.0), (200.0, 410.0)), LATER + 30, &out);
        assert!(frames(&out).is_empty(), "two fingers wait for the slop");
        p.fingers(&two((100.0, 460.0), (200.0, 460.0)), LATER + 40, &out);
        assert_eq!(
            frames(&out)[0],
            [(0, FingerPhase::Down), (1, FingerPhase::Down)]
        );
    }

    #[test]
    fn without_native_touch_one_finger_does_nothing() {
        let (mut p, out) = (pad(), Recorder::default());
        p.fingers(&at(&[(3, 500.0, 500.0)]), LATER, &out);
        p.fingers(&[], LATER + 10, &out);
        assert!(frames(&out).is_empty(), "no real touch");
        assert!(out.scrolls.lock().unwrap().is_empty());
    }

    /// The pen wins: its hover cancels every finger, so nothing clicks.
    #[test]
    fn the_pen_coming_near_cancels_a_direct_touch() {
        let out = Recorder::default();
        let mut p = touch_pad(&out);
        p.fingers(&at(&[(3, 500.0, 500.0), (4, 600.0, 500.0)]), LATER, &out);
        p.pen(&[pen_at(10.0, 300.0, PenContact::Hover)], &out);
        p.fingers(&at(&[(4, 610.0, 500.0)]), LATER + 20, &out);
        p.fingers(&[], LATER + 30, &out);
        assert_eq!(
            frames(&out),
            [
                [(0, FingerPhase::Down), (1, FingerPhase::Down)],
                [(0, FingerPhase::Cancel), (1, FingerPhase::Cancel)]
            ]
        );
    }

    #[test]
    fn the_os_cancelling_the_fingers_cancels_a_direct_touch_and_the_next_one_goes_again() {
        let out = Recorder::default();
        let mut p = touch_pad(&out);
        p.fingers(&at(&[(3, 500.0, 500.0)]), LATER, &out);
        p.cancel_fingers(LATER + 10, &out);
        // Android starts over without lifting the fingers it cancelled.
        p.fingers(&at(&[(8, 500.0, 500.0)]), LATER + 20, &out);
        assert_eq!(
            frames(&out),
            [
                [(0, FingerPhase::Down)],
                [(0, FingerPhase::Cancel)],
                [(0, FingerPhase::Down)]
            ]
        );
    }

    /// The OS rejecting a palm next to a finger: the palm's contact is
    /// cancelled (no click), the finger goes on and lifts as usual.
    #[test]
    fn a_cancelled_finger_is_cancelled_and_the_others_go_on() {
        let out = Recorder::default();
        let mut p = touch_pad(&out);
        p.fingers(&at(&[(3, 500.0, 500.0), (4, 700.0, 600.0)]), LATER, &out);
        p.finger_cancelled(4, LATER + 5, &out);
        p.fingers(&at(&[(3, 510.0, 500.0)]), LATER + 10, &out);
        p.fingers(&[], LATER + 20, &out);
        assert_eq!(
            frames(&out),
            [
                vec![(0, FingerPhase::Down), (1, FingerPhase::Down)],
                vec![(0, FingerPhase::Move), (1, FingerPhase::Cancel)],
                vec![(0, FingerPhase::Move)],
                vec![(0, FingerPhase::Up)]
            ]
        );
    }

    /// The cancelled finger's id is free again, and the finger is not
    /// taken up again if the client lists it once more.
    #[test]
    fn a_cancelled_fingers_id_is_free_and_the_finger_stays_out() {
        let out = Recorder::default();
        let mut p = touch_pad(&out);
        p.fingers(&at(&[(3, 500.0, 500.0), (4, 700.0, 600.0)]), LATER, &out);
        p.finger_cancelled(3, LATER + 5, &out);
        p.fingers(
            &at(&[(3, 500.0, 500.0), (4, 700.0, 600.0)]),
            LATER + 10,
            &out,
        );
        p.fingers(
            &at(&[(4, 700.0, 600.0), (5, 100.0, 600.0)]),
            LATER + 20,
            &out,
        );
        let sent = frames(&out);
        assert_eq!(sent[1], [(0, FingerPhase::Cancel), (1, FingerPhase::Move)]);
        assert_eq!(sent[2], [(1, FingerPhase::Move)]);
        assert_eq!(sent[3], [(0, FingerPhase::Down), (1, FingerPhase::Move)]);
    }

    /// Losing one of a gesture's two fingers ends the gesture without a
    /// click, as a whole.
    #[test]
    fn a_cancelled_finger_of_a_two_finger_gesture_cancels_the_gesture() {
        let (mut p, out) = (pad(), Recorder::default());
        p.set_native_touch(true, &out);
        p.pen(&[pen_at(10.0, 300.0, PenContact::Hover)], &out);
        p.fingers(&two((100.0, 400.0), (200.0, 400.0)), 2, &out);
        p.fingers(&two((100.0, 460.0), (200.0, 460.0)), 3, &out);
        p.finger_cancelled(9, 3, &out);
        p.fingers(&two((100.0, 470.0), (200.0, 470.0))[..1], 4, &out);
        p.fingers(&[], 5, &out);
        assert_eq!(
            frames(&out),
            [
                vec![(0, FingerPhase::Down), (1, FingerPhase::Down)],
                vec![(0, FingerPhase::Move), (1, FingerPhase::Move)],
                vec![(0, FingerPhase::Cancel), (1, FingerPhase::Cancel)]
            ]
        );
    }

    #[test]
    fn turning_finger_touch_off_cancels_a_direct_touch() {
        let out = Recorder::default();
        let mut p = touch_pad(&out);
        p.fingers(&at(&[(3, 500.0, 500.0)]), LATER, &out);
        p.set_finger_touch(false, &out);
        p.fingers(&at(&[(3, 520.0, 500.0)]), LATER + 10, &out);
        p.fingers(&[], LATER + 20, &out);
        assert_eq!(
            frames(&out),
            [[(0, FingerPhase::Down)], [(0, FingerPhase::Cancel)]]
        );
    }

    /// The pen touching down (not only hovering) wins too.
    #[test]
    fn the_pen_touching_down_cancels_a_direct_touch() {
        let out = Recorder::default();
        let mut p = touch_pad(&out);
        p.fingers(&at(&[(3, 500.0, 500.0)]), LATER, &out);
        let pen = RawPen {
            t_us: LATER + 10,
            ..pen_at(10.0, 300.0, PenContact::Contact)
        };
        p.pen(&[pen], &out);
        assert_eq!(
            frames(&out),
            [[(0, FingerPhase::Down)], [(0, FingerPhase::Cancel)]]
        );
    }

    /// The OS cancelling a finger that is no contact (a sixth one, or one
    /// it never reported) sends nothing, and the contacts go on.
    #[test]
    fn cancelling_a_finger_that_is_no_contact_sends_nothing() {
        let out = Recorder::default();
        let mut p = touch_pad(&out);
        let hand = [
            (10, 100.0, 500.0),
            (11, 200.0, 500.0),
            (12, 300.0, 500.0),
            (13, 400.0, 500.0),
            (14, 500.0, 500.0),
            (15, 600.0, 500.0),
        ];
        p.fingers(&at(&hand), LATER, &out);
        p.finger_cancelled(15, LATER + 10, &out);
        p.finger_cancelled(99, LATER + 10, &out);
        assert_eq!(frames(&out).len(), 1, "nothing after the first frame");
        p.fingers(&at(&hand[..5]), LATER + 20, &out);
        assert_eq!(
            frames(&out)[1],
            (0..5).map(|id| (id, FingerPhase::Move)).collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_sixth_finger_is_ignored_and_ids_stay_with_their_fingers() {
        let out = Recorder::default();
        let mut p = touch_pad(&out);
        let hand = [
            (10, 100.0, 500.0),
            (11, 200.0, 500.0),
            (12, 300.0, 500.0),
            (13, 400.0, 500.0),
            (14, 500.0, 500.0),
            (15, 600.0, 500.0),
        ];
        p.fingers(&at(&hand), LATER, &out);
        // The second finger lifts; a new one takes its free id, the sixth
        // (still down) stays ignored.
        let mut rest: Vec<_> = hand.iter().copied().filter(|f| f.0 != 11).collect();
        p.fingers(&at(&rest), LATER + 10, &out);
        rest.push((16, 700.0, 500.0));
        p.fingers(&at(&rest), LATER + 20, &out);
        let sent = frames(&out);
        assert_eq!(
            sent[0],
            (0..5).map(|id| (id, FingerPhase::Down)).collect::<Vec<_>>()
        );
        assert_eq!(
            sent[1],
            [
                (0, FingerPhase::Move),
                (1, FingerPhase::Up),
                (2, FingerPhase::Move),
                (3, FingerPhase::Move),
                (4, FingerPhase::Move)
            ]
        );
        assert_eq!(
            sent[2],
            [
                (0, FingerPhase::Move),
                (1, FingerPhase::Down),
                (2, FingerPhase::Move),
                (3, FingerPhase::Move),
                (4, FingerPhase::Move)
            ]
        );
        let touches = out.touches.lock().unwrap();
        let new = touches[2][1];
        assert!(
            (new.x - 0.7).abs() < 1e-6,
            "id 1 is the new finger: {new:?}"
        );
    }

    /// A finger lifting and another landing in the same event never share
    /// an id within one frame.
    #[test]
    fn a_lifted_fingers_id_is_not_reused_in_the_same_frame() {
        let out = Recorder::default();
        let mut p = touch_pad(&out);
        p.fingers(&at(&[(3, 500.0, 500.0)]), LATER, &out);
        p.fingers(&at(&[(4, 600.0, 500.0)]), LATER + 10, &out);
        assert_eq!(
            frames(&out)[1],
            [(0, FingerPhase::Up), (1, FingerPhase::Down)]
        );
    }

    /// The computer stops taking plain touch (it lost the picture) during
    /// a direct touch: the touch is cancelled, so no move or lift without
    /// its `Down` reaches a computer that maps fingers at the pen cursor.
    #[test]
    fn native_touch_going_away_cancels_a_direct_touch() {
        let out = Recorder::default();
        let mut p = touch_pad(&out);
        p.fingers(&at(&[(3, 500.0, 500.0)]), LATER, &out);
        p.set_native_touch(false, &out);
        p.fingers(&at(&[(3, 520.0, 500.0)]), LATER + 10, &out);
        p.fingers(&[], LATER + 20, &out);
        assert_eq!(
            frames(&out),
            [[(0, FingerPhase::Down)], [(0, FingerPhase::Cancel)]]
        );
    }

    /// While the computer's pen is on another tablet, one finger here does
    /// nothing: it would take the pen from that tablet mid-hover.
    #[test]
    fn with_the_pen_on_another_tablet_one_finger_does_nothing() {
        let out = Recorder::default();
        let mut p = touch_pad(&out);
        p.set_pen_elsewhere(true, &out);
        p.fingers(&at(&[(3, 500.0, 500.0)]), LATER, &out);
        p.fingers(&at(&[(3, 600.0, 500.0)]), LATER + 10, &out);
        p.fingers(&[], LATER + 20, &out);
        assert!(frames(&out).is_empty(), "the two-finger rules");

        // Back on this computer's side: the next finger touches.
        p.set_pen_elsewhere(false, &out);
        p.fingers(&at(&[(3, 500.0, 500.0)]), LATER + 30, &out);
        p.fingers(&[], LATER + 40, &out);
        assert_eq!(
            frames(&out),
            [[(0, FingerPhase::Down)], [(0, FingerPhase::Up)]]
        );
    }

    /// The pen going to another tablet during a direct touch wins, as this
    /// tablet's own pen does: the touch is cancelled without a click.
    #[test]
    fn the_pen_going_to_another_tablet_cancels_a_direct_touch() {
        let out = Recorder::default();
        let mut p = touch_pad(&out);
        p.fingers(&at(&[(3, 500.0, 500.0)]), LATER, &out);
        p.set_pen_elsewhere(true, &out);
        p.fingers(&at(&[(3, 520.0, 500.0)]), LATER + 10, &out);
        p.fingers(&[], LATER + 20, &out);
        assert_eq!(
            frames(&out),
            [[(0, FingerPhase::Down)], [(0, FingerPhase::Cancel)]]
        );
    }

    #[test]
    fn the_mode_is_chosen_when_the_first_finger_lands() {
        // Not direct at the first finger (the pen was near): a second
        // finger much later still follows the two-finger rules.
        let out = Recorder::default();
        let mut p = touch_pad(&out);
        p.fingers(&at(&[(3, 500.0, 500.0)]), 500_000, &out);
        p.fingers(
            &at(&[(3, 500.0, 500.0), (4, 600.0, 500.0)]),
            3_000_000,
            &out,
        );
        p.fingers(&[], 3_000_010, &out);
        assert!(frames(&out).is_empty(), "the two-finger rules");
    }
}

//! Windows pen injection via a synthetic pointer device (`PT_PEN`).
//!
//! Requires Windows 10 1809+. No admin rights or drivers. Applications see a
//! real pen: pressure, tilt, rotation, barrel button and eraser, Windows Ink
//! and handwriting recognition all work.
//!
//! Limits: by design Windows doesn't let a normal process inject into
//! elevated (admin) windows (UIPI); see the Advanced options in
//! `docs/architecture.md`. Coordinates are physical pixels, so the host
//! process must be per-monitor DPI aware.
//!
//! Flag sequences follow Microsoft's documentation for
//! `InjectSyntheticPointerInput`; Sunshine's GPL implementation was used as a
//! cross-check of the conventions, no code was copied.

use std::time::{Duration, Instant};

use ib_geometry::{DesktopPoint, Region};
use ib_protocol::{Buttons, PenFeatures, PenSample, Tool};
use windows::Win32::Foundation::{LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::UI::Controls::{
    CreateSyntheticPointerDevice, DestroySyntheticPointerDevice, HSYNTHETICPOINTERDEVICE,
    POINTER_FEEDBACK_DEFAULT, POINTER_TYPE_INFO, POINTER_TYPE_INFO_0,
};
use windows::Win32::UI::HiDpi::{
    GetAwarenessFromDpiAwarenessContext, GetThreadDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_MOUSE, MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEINPUT, SendInput,
};
use windows::Win32::UI::Input::Pointer::{
    InjectSyntheticPointerInput, POINTER_CHANGE_FIRSTBUTTON_DOWN, POINTER_CHANGE_FIRSTBUTTON_UP,
    POINTER_CHANGE_NONE, POINTER_FLAG_CANCELED, POINTER_FLAG_DOWN, POINTER_FLAG_FIRSTBUTTON,
    POINTER_FLAG_INCONTACT, POINTER_FLAG_INRANGE, POINTER_FLAG_PRIMARY, POINTER_FLAG_UP,
    POINTER_FLAG_UPDATE, POINTER_FLAGS, POINTER_INFO, POINTER_PEN_INFO, POINTER_TOUCH_INFO,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, PEN_FLAG_BARREL, PEN_FLAG_ERASER, PEN_FLAG_INVERTED, PEN_MASK_PRESSURE,
    PEN_MASK_ROTATION, PEN_MASK_TILT_X, PEN_MASK_TILT_Y, PT_PEN, PT_TOUCH, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, TOUCH_MASK_CONTACTAREA,
};
use windows::core::BOOL;

use crate::primary::PrimaryTouch;
use crate::tracker::{PenTracker, Step, inject_steps};
use crate::{InjectError, KeySink, PenSink, PointerSink, TouchPoint};
use ib_protocol::TouchPhase;

/// Windows reports pen pressure in `0..=1024`.
const MAX_PRESSURE: f32 = 1024.0;

/// Wheel units per pixel of content movement. One notch (`WHEEL_DELTA` =
/// 120) scrolls about 100 px in most apps, so content tracks the fingers;
/// modern apps honour sub-notch (high-resolution) amounts.
const WHEEL_PER_PX: f64 = 1.2;

/// Rejected pen moves in a row that are dropped before the pen is resynced.
/// A move the OS rejects leaves its pen where it was, so it only loses that
/// sample; resyncing at once would lift the pen and break the stroke.
const MAX_DROPPED_MOVES: u32 = 3;

/// Whether a rejected event, the `in_row`th rejected in a row, needs a
/// resync: a transition always does, a move only after [`MAX_DROPPED_MOVES`].
fn resync_after_rejection(moves_only: bool, in_row: u32) -> bool {
    !moves_only || in_row >= MAX_DROPPED_MOVES
}

/// Maximum simultaneous fingers on the synthetic touch device.
const MAX_TOUCHES: u32 = ib_protocol::TouchContact::MAX as u32;

#[derive(Debug)]
pub struct WindowsPenSink {
    device: HSYNTHETICPOINTERDEVICE,
    tracker: PenTracker,
    /// The last point the OS accepted; where the pen lifts on a resync.
    last_point: POINT,
    /// Synthetic touch device, created on first use.
    touch_device: Option<HSYNTHETICPOINTERDEVICE>,
    /// Which touch contact carries `POINTER_FLAG_PRIMARY`.
    primary: PrimaryTouch,
    /// Wheel units not sent yet (apps without high-resolution support act
    /// on whole notches; the remainder carries over).
    wheel_rest: (f64, f64),
    /// Desktop position of the display being drawn on: positions from the
    /// host are relative to it.
    origin: (f64, f64),
    /// When the last pen sample arrived; a rejection logs the gap since it.
    last_emit: Option<Instant>,
    /// Pen moves rejected in a row, see [`MAX_DROPPED_MOVES`].
    rejected_moves: u32,
}

// SAFETY: a synthetic pointer device handle is a process-wide user32 object,
// not tied to the creating thread. The host uses each sink from one pen thread.
unsafe impl Send for WindowsPenSink {}

/// The monitors on the desktop: their device names (`\\.\DISPLAY{n}`)
/// and desktop rectangles in physical pixels.
fn monitor_rects() -> Vec<(String, Region)> {
    unsafe extern "system" fn visit(
        monitor: HMONITOR,
        _dc: HDC,
        _rect: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        // SAFETY: `data` is the list passed below, alive for the whole
        // enumeration and used by this thread only.
        let found = unsafe { &mut *(data.0 as *mut Vec<(String, Region)>) };
        let mut info = MONITORINFOEXW {
            monitorInfo: MONITORINFO {
                cbSize: size_of::<MONITORINFOEXW>() as u32,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: valid monitor handle; `info` is a MONITORINFOEXW with its size set.
        if unsafe { GetMonitorInfoW(monitor, (&raw mut info).cast()) }.as_bool() {
            let len = info
                .szDevice
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(info.szDevice.len());
            let r = info.monitorInfo.rcMonitor;
            found.push((
                String::from_utf16_lossy(&info.szDevice[..len]),
                Region {
                    x: r.left,
                    y: r.top,
                    width: (r.right - r.left).max(0).cast_unsigned(),
                    height: (r.bottom - r.top).max(0).cast_unsigned(),
                },
            ));
        }
        true.into()
    }
    let mut found: Vec<(String, Region)> = Vec::new();
    // SAFETY: the callback only touches `found`, which outlives the call.
    // A failure leaves the list short: callers treat a monitor not listed
    // as not on the desktop, which only affects the log and the fallback.
    let _ =
        unsafe { EnumDisplayMonitors(None, None, Some(visit), LPARAM(&raw mut found as isize)) };
    found
}

/// The calling thread's DPI awareness, for the log: monitor rectangles and
/// pen points are physical pixels only when it is per-monitor aware (2);
/// 1 is system aware, 0 unaware (Windows then scales coordinates), -1
/// invalid.
fn dpi_awareness() -> i32 {
    // SAFETY: plain FFI calls without pointers on the thread's own context.
    unsafe { GetAwarenessFromDpiAwarenessContext(GetThreadDpiAwarenessContext()) }.0
}

/// The desktop rectangle of the monitor Windows numbers `id`
/// (`\\.\DISPLAY{id}`), the id the capture backend lists displays by.
fn monitor_rect(id: u64) -> Option<Region> {
    let device = format!("\\\\.\\DISPLAY{id}");
    monitor_rects()
        .into_iter()
        .find_map(|(name, r)| (name == device).then_some(r))
}

/// The monitor among `monitors` that contains desktop pixel `(x, y)`.
fn containing(monitors: &[Region], x: i32, y: i32) -> Option<Region> {
    monitors.iter().copied().find(|r| {
        let (dx, dy) = (i64::from(x) - i64::from(r.x), i64::from(y) - i64::from(r.y));
        (0..i64::from(r.width)).contains(&dx) && (0..i64::from(r.height)).contains(&dy)
    })
}

impl WindowsPenSink {
    /// A position on the shown display as a desktop pixel.
    fn pixel(&self, at: DesktopPoint) -> POINT {
        POINT {
            x: (at.x + self.origin.0).round() as i32,
            y: (at.y + self.origin.1).round() as i32,
        }
    }

    /// Adds diagnostics to a rejection: whether the point is on a monitor,
    /// and how soon after the previous sample it came. Enumerates the
    /// monitors, so it is used only for rejected events.
    fn explain(e: InjectError, point: POINT, gap: Option<Duration>) -> InjectError {
        let InjectError::Rejected(message) = e else {
            return e;
        };
        let all: Vec<Region> = monitor_rects().into_iter().map(|(_, r)| r).collect();
        let on = containing(&all, point.x, point.y).map_or_else(
            || format!("on no monitor (monitors {all:?})"),
            |r| format!("on monitor {r:?}"),
        );
        let gap = gap.map_or_else(
            || "first sample".to_owned(),
            |g| format!("{} us after the previous sample", g.as_micros()),
        );
        InjectError::Rejected(format!("{message} [point {on}; {gap}]"))
    }

    pub fn new() -> Result<Self, InjectError> {
        // SAFETY: plain FFI call with valid constant arguments.
        let device = unsafe { CreateSyntheticPointerDevice(PT_PEN, 1, POINTER_FEEDBACK_DEFAULT) }
            .map_err(|e| {
            InjectError::Unavailable(format!(
                "Windows refused to create a synthetic pen (needs Windows 10 1809 or newer): {e}"
            ))
        })?;
        Ok(Self {
            device,
            tracker: PenTracker::new(),
            last_point: POINT::default(),
            touch_device: None,
            primary: PrimaryTouch::default(),
            wheel_rest: (0.0, 0.0),
            origin: (0.0, 0.0),
            last_emit: None,
            rejected_moves: 0,
        })
    }

    fn inject(&self, step: Step, sample: &PenSample, point: POINT) -> Result<(), InjectError> {
        let mut flags = POINTER_FLAG_PRIMARY;
        if step.in_range {
            flags |= POINTER_FLAG_INRANGE;
        }
        if step.in_contact {
            flags |= POINTER_FLAG_INCONTACT | POINTER_FLAG_FIRSTBUTTON;
        }
        flags |= if step.down {
            POINTER_FLAG_DOWN
        } else if step.up {
            POINTER_FLAG_UP
        } else {
            POINTER_FLAG_UPDATE
        };
        let button_change = if step.down {
            POINTER_CHANGE_FIRSTBUTTON_DOWN
        } else if step.up {
            POINTER_CHANGE_FIRSTBUTTON_UP
        } else {
            POINTER_CHANGE_NONE
        };

        let mut pen_flags = 0;
        if sample.buttons.contains(Buttons::BARREL) {
            pen_flags |= PEN_FLAG_BARREL;
        }
        if sample.tool == Tool::Eraser && step.in_range {
            pen_flags |= PEN_FLAG_INVERTED;
            if step.in_contact {
                pen_flags |= PEN_FLAG_ERASER;
            }
        }

        let pressure = if step.in_contact {
            (sample.pressure * MAX_PRESSURE).round() as u32
        } else {
            0
        };
        let info = POINTER_TYPE_INFO {
            r#type: PT_PEN,
            Anonymous: POINTER_TYPE_INFO_0 {
                penInfo: POINTER_PEN_INFO {
                    pointerInfo: POINTER_INFO {
                        pointerType: PT_PEN,
                        pointerFlags: POINTER_FLAGS(flags.0),
                        ptPixelLocation: point,
                        ButtonChangeType: button_change,
                        ..Default::default()
                    },
                    penFlags: pen_flags,
                    penMask: PEN_MASK_PRESSURE
                        | PEN_MASK_ROTATION
                        | PEN_MASK_TILT_X
                        | PEN_MASK_TILT_Y,
                    pressure: pressure.min(1024),
                    rotation: (sample.rotation.round() as u32) % 360,
                    tiltX: sample.tilt_x.round() as i32,
                    tiltY: sample.tilt_y.round() as i32,
                },
            },
        };
        // SAFETY: `device` is valid for the lifetime of `self`; `info` is a
        // fully initialised pen record.
        unsafe { InjectSyntheticPointerInput(self.device, &[info]) }.map_err(|e| {
            // Full detail, so a rejection can be diagnosed from the log.
            InjectError::Rejected(format!(
                "{e} [step {step:?}, flags {:#x}, pen flags {pen_flags:#x}, at ({}, {}), pressure {pressure}, \
                 tilt ({}, {}), tool {:?}]",
                flags.0, point.x, point.y, sample.tilt_x, sample.tilt_y, sample.tool
            ))
        })
    }

    /// Puts Windows' pen back into a known state (not touching, out of
    /// range) after a rejected event, so the pen can never stay "pressed"
    /// and turn hover into drags. `touching` is whether Windows' pen is
    /// down after the events it accepted (the tracker is already past
    /// them); it lifts at `last_point`. Errors are ignored: this is best
    /// effort.
    fn resync(&mut self, touching: bool) {
        let leave = PenSample {
            state: ib_protocol::PenState::OutOfRange,
            ..PenSample::default()
        };
        let point = self.last_point;
        self.tracker = PenTracker::new();
        if touching {
            let _ = self.inject(
                Step {
                    in_range: true,
                    up: true,
                    ..Step::default()
                },
                &leave,
                point,
            );
        }
        let _ = self.inject(Step::default(), &leave, point);
    }
}

impl PenSink for WindowsPenSink {
    fn name(&self) -> &'static str {
        "windows-pointer"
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
        let now = Instant::now();
        let gap = self.last_emit.map(|t| now.duration_since(t));
        self.last_emit = Some(now);
        let point = self.pixel(at);
        let (was_in_range, was_touching) = (self.tracker.in_range(), self.tracker.in_contact());
        let steps = self.tracker.step(sample.state);
        let moves_only = matches!(steps.as_slice(), [step] if step.moves_only(was_in_range));
        let done = inject_steps(was_touching, &steps, |step| {
            self.inject(step, sample, point)
        });
        if done.accepted > 0 {
            self.last_point = point;
        }
        let Some(e) = done.error else {
            self.rejected_moves = 0;
            return Ok(());
        };
        let e = Self::explain(e, point, gap);
        self.rejected_moves += 1;
        // A rejected move leaves Windows' pen in the tracked state: drop
        // the sample. Transitions, and repeatedly rejected moves, resync.
        if resync_after_rejection(moves_only, self.rejected_moves) {
            self.rejected_moves = 0;
            self.resync(done.touching);
        }
        Err(e)
    }

    fn set_display(&mut self, id: u64, bounds: Region) {
        self.rejected_moves = 0;
        // A display that is gone leaves the pen on the main one, where
        // the host's capture falls back too.
        let dpi_awareness = dpi_awareness();
        let monitor = monitor_rect(id);
        self.origin = monitor.map_or((0.0, 0.0), |r| (f64::from(r.x), f64::from(r.y)));
        match monitor {
            Some(monitor) if (monitor.width, monitor.height) == (bounds.width, bounds.height) => {
                tracing::info!(
                    display = id,
                    ?monitor,
                    dpi_awareness,
                    "the pen draws on this monitor"
                );
            }
            Some(monitor) => tracing::warn!(
                display = id,
                ?monitor,
                shown = ?bounds,
                dpi_awareness,
                "the pen draws on a monitor of another size than the display shown"
            ),
            None => tracing::warn!(
                display = id,
                dpi_awareness,
                "the display is not on the desktop; the pen draws on the main display"
            ),
        }
    }

    fn release(&mut self) -> Result<(), InjectError> {
        let leave = PenSample {
            state: ib_protocol::PenState::OutOfRange,
            ..PenSample::default()
        };
        let was_touching = self.tracker.in_contact();
        let steps = self.tracker.step(leave.state);
        let point = self.last_point;
        let done = inject_steps(was_touching, &steps, |step| {
            self.inject(step, &leave, point)
        });
        match done.error {
            None => Ok(()),
            Some(e) => {
                self.resync(done.touching);
                Err(e)
            }
        }
    }

    fn pointer(&mut self) -> Option<&mut dyn PointerSink> {
        Some(self)
    }

    fn keys(&mut self) -> Option<&mut dyn KeySink> {
        Some(self)
    }
}

impl PointerSink for WindowsPenSink {
    /// Synthetic touch is a real touchscreen to Windows and its apps.
    fn native_touch(&mut self) -> bool {
        true
    }

    fn touch(&mut self, frame: &[TouchPoint]) -> Result<(), InjectError> {
        if frame.is_empty() {
            return Ok(());
        }
        let device = if let Some(d) = self.touch_device {
            d
        } else {
            // SAFETY: plain FFI call with valid constant arguments.
            let d = unsafe {
                CreateSyntheticPointerDevice(PT_TOUCH, MAX_TOUCHES, POINTER_FEEDBACK_DEFAULT)
            }
            .map_err(|e| {
                InjectError::Unavailable(format!("Windows refused a synthetic touch device: {e}"))
            })?;
            self.touch_device = Some(d);
            d
        };
        let frame = &frame[..frame.len().min(MAX_TOUCHES as usize)];
        // The primary contact keeps the flag for its whole life, as on a
        // real touchscreen (not whichever finger comes first in a frame).
        let primary = self.primary.frame(frame);
        let infos: Vec<POINTER_TYPE_INFO> = frame
            .iter()
            .zip(primary)
            .map(|(t, primary)| {
                let flags = match t.phase {
                    TouchPhase::Down => {
                        POINTER_FLAG_DOWN | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT
                    }
                    TouchPhase::Move => {
                        POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT
                    }
                    TouchPhase::Up => POINTER_FLAG_UP,
                    TouchPhase::Cancel => POINTER_FLAG_UP | POINTER_FLAG_CANCELED,
                };
                let flags = if primary {
                    flags | POINTER_FLAG_PRIMARY
                } else {
                    flags
                };
                let p = self.pixel(t.at);
                POINTER_TYPE_INFO {
                    r#type: PT_TOUCH,
                    Anonymous: POINTER_TYPE_INFO_0 {
                        touchInfo: POINTER_TOUCH_INFO {
                            pointerInfo: POINTER_INFO {
                                pointerType: PT_TOUCH,
                                pointerId: u32::from(t.id),
                                pointerFlags: POINTER_FLAGS(flags.0),
                                ptPixelLocation: p,
                                ..Default::default()
                            },
                            touchMask: TOUCH_MASK_CONTACTAREA,
                            // A fingertip-sized contact area.
                            rcContact: RECT {
                                left: p.x - 4,
                                top: p.y - 4,
                                right: p.x + 4,
                                bottom: p.y + 4,
                            },
                            ..Default::default()
                        },
                    },
                }
            })
            .collect();
        // SAFETY: `device` is a live touch device and `infos` are fully
        // initialised touch records, one per finger of the frame.
        unsafe { InjectSyntheticPointerInput(device, &infos) }
            .map_err(|e| InjectError::Rejected(e.to_string()))
    }

    fn scroll(&mut self, dx_px: f64, dy_px: f64) -> Result<(), InjectError> {
        // Content down → wheel up (positive); content right → scroll left
        // (negative horizontal wheel).
        let wy = self.wheel_rest.1 + dy_px * WHEEL_PER_PX;
        let wx = self.wheel_rest.0 - dx_px * WHEEL_PER_PX;
        let (iy, ix) = (wy.trunc() as i32, wx.trunc() as i32);
        self.wheel_rest = (wx - f64::from(ix), wy - f64::from(iy));
        let mut inputs = Vec::with_capacity(2);
        if iy != 0 {
            inputs.push(mouse_input(0, 0, iy.cast_unsigned(), MOUSEEVENTF_WHEEL));
        }
        if ix != 0 {
            inputs.push(mouse_input(0, 0, ix.cast_unsigned(), MOUSEEVENTF_HWHEEL));
        }
        send_inputs(&inputs)
    }

    fn move_pointer(&mut self, at: DesktopPoint) -> Result<(), InjectError> {
        let at = DesktopPoint {
            x: at.x + self.origin.0,
            y: at.y + self.origin.1,
        };
        // Absolute coordinates are normalised to 0..=65535 over the virtual desktop.
        // SAFETY: plain FFI calls without pointers.
        let (vx, vy, vw, vh) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
                GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
            )
        };
        let nx = ((at.x - f64::from(vx)) * 65535.0 / f64::from(vw - 1).max(1.0)).round() as i32;
        let ny = ((at.y - f64::from(vy)) * 65535.0 / f64::from(vh - 1).max(1.0)).round() as i32;
        send_inputs(&[mouse_input(
            nx,
            ny,
            0,
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        )])
    }
}

impl KeySink for WindowsPenSink {
    fn type_text(&mut self, text: &str) -> Result<(), InjectError> {
        send_inputs(&crate::windows_keys::text_inputs(text))
    }

    fn key(
        &mut self,
        key: ib_protocol::Key,
        modifiers: ib_protocol::Modifiers,
    ) -> Result<(), InjectError> {
        let inputs = crate::windows_keys::key_inputs(key, modifiers)
            .ok_or_else(|| crate::windows_keys::unknown_key(key))?;
        send_inputs(&inputs)
    }
}

impl Drop for WindowsPenSink {
    fn drop(&mut self) {
        let _ = self.release();
        // SAFETY: the handle came from CreateSyntheticPointerDevice and is
        // destroyed exactly once.
        unsafe { DestroySyntheticPointerDevice(self.device) };
        if let Some(d) = self.touch_device.take() {
            // SAFETY: created once by CreateSyntheticPointerDevice, destroyed once.
            unsafe { DestroySyntheticPointerDevice(d) };
        }
    }
}

fn mouse_input(dx: i32, dy: i32, data: u32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

fn send_inputs(inputs: &[INPUT]) -> Result<(), InjectError> {
    if inputs.is_empty() {
        return Ok(());
    }
    // INPUT is a few dozen bytes; the size always fits in i32.
    let size = i32::try_from(size_of::<INPUT>()).expect("INPUT size fits in i32");
    // SAFETY: `inputs` is a valid slice of fully initialised INPUT records.
    let sent = unsafe { SendInput(inputs, size) };
    if sent as usize == inputs.len() {
        Ok(())
    } else {
        Err(InjectError::Rejected(
            "SendInput dropped input events".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn region(x: i32, y: i32, width: u32, height: u32) -> Region {
        Region {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn a_point_is_found_on_its_monitor_and_not_past_its_edges() {
        let main = region(0, 0, 2560, 1600);
        let extra = region(2560, 0, 1600, 2560);
        let all = [main, extra];
        assert_eq!(containing(&all, 1352, 676), Some(main));
        assert_eq!(containing(&all, 2560, 2559), Some(extra));
        assert_eq!(containing(&all, 4160, 100), None, "right of the extra one");
        assert_eq!(containing(&all, 100, 1600), None, "below the main one");
        assert_eq!(containing(&all, -1, 0), None);
    }

    #[test]
    fn a_rejected_move_is_dropped_and_a_rejected_transition_resyncs() {
        assert!(!resync_after_rejection(true, 1));
        assert!(!resync_after_rejection(true, MAX_DROPPED_MOVES - 1));
        assert!(
            resync_after_rejection(true, MAX_DROPPED_MOVES),
            "stuck moves"
        );
        assert!(resync_after_rejection(false, 1));
    }

    /// Reads the real monitor layout and changes nothing (no input, no
    /// display change); ignored as it depends on the machine's monitors.
    /// On Windows, with `--nocapture` to print the layout:
    /// `cargo test -p ib-inject -- --ignored --nocapture monitors_are_found`.
    #[test]
    #[ignore = "reads the real monitors"]
    fn monitors_are_found_by_their_number() {
        let listed = monitor_rects();
        for (name, rect) in &listed {
            println!("{name}: {rect:?}");
            let number: u64 = name
                .rsplit("DISPLAY")
                .next()
                .and_then(|n| n.parse().ok())
                .expect("a display device name");
            assert_eq!(monitor_rect(number), Some(*rect));
        }
        let all: Vec<Region> = listed.iter().map(|(_, r)| *r).collect();
        assert!(containing(&all, 0, 0).is_some(), "no main monitor: {all:?}");
    }
}

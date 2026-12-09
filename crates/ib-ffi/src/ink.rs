//! Local ink, the same on every client: the stroke the tablet draws itself
//! the moment the pen moves, before the computer's picture of it arrives (a
//! capture, an encode and a network trip later). It is a bridge only, so
//! it is a short trail behind the pen tip: each piece stays for about the
//! measured latency, until the real stroke is under it, and then fades
//! within a few frames. Clients draw what [`InkTrail::visible`] returns.
//!
//! While the computer's pen is on another tablet ([`Session::pen_elsewhere`])
//! this tablet's strokes don't land, so no ink is shown. The trail still
//! takes the points: a stroke that takes the pen back shows its trail as
//! soon as the computer says so, about a round trip later.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use crate::Session;

/// How long a piece of ink takes to fade once its time is up.
const FADE: Duration = Duration::from_millis(40);
/// How long ink stays before anything is measured.
const HOLD_UNMEASURED: Duration = Duration::from_millis(80);
/// Bounds for the hold: a bad measurement must neither hide the ink at once
/// nor bring back a long grey line.
const HOLD_MIN: Duration = Duration::from_millis(30);
const HOLD_MAX: Duration = Duration::from_millis(200);

/// One straight piece of local ink, in view units, with its opacity now
/// (1 = the full ink colour, 0 = gone).
#[derive(Debug, Clone, Copy, PartialEq, uniffi::Record)]
pub struct InkSegment {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    /// 0 to 1, as the pen reported it; the client picks the width.
    pub pressure: f32,
    pub alpha: f32,
}

/// The trail's state (no clock, no I/O: times are given).
#[derive(Debug, Default)]
pub(crate) struct Trail {
    pieces: VecDeque<(Instant, InkSegment)>,
    last: Option<(f32, f32)>,
}

impl Trail {
    pub(crate) fn pen_to(&mut self, x: f32, y: f32, pressure: f32, now: Instant) {
        if let Some((x0, y0)) = self.last {
            self.pieces.push_back((
                now,
                InkSegment {
                    x0,
                    y0,
                    x1: x,
                    y1: y,
                    pressure: pressure.clamp(0.0, 1.0),
                    alpha: 1.0,
                },
            ));
        }
        self.last = Some((x, y));
    }

    /// The pen lifted: the next stroke doesn't join this one.
    pub(crate) fn lift(&mut self) {
        self.last = None;
    }

    pub(crate) fn clear(&mut self) {
        self.pieces.clear();
        self.last = None;
    }

    /// The pieces still shown at `now`, oldest first; drops the rest.
    pub(crate) fn visible(&mut self, now: Instant, hold: Duration) -> Vec<InkSegment> {
        let gone = hold + FADE;
        while self
            .pieces
            .front()
            .is_some_and(|(t, _)| now.saturating_duration_since(*t) >= gone)
        {
            self.pieces.pop_front();
        }
        self.pieces
            .iter()
            .map(|(t, s)| {
                let age = now.saturating_duration_since(*t);
                let fading = age.saturating_sub(hold);
                let alpha = 1.0 - fading.as_secs_f32() / FADE.as_secs_f32();
                InkSegment {
                    alpha: alpha.clamp(0.0, 1.0),
                    ..*s
                }
            })
            .collect()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.pieces.is_empty()
    }
}

/// What is drawn of the trail's `visible` pieces: nothing while the pen is
/// on another tablet (`hidden`). The pieces are kept, and fade as usual.
fn shown(visible: Vec<InkSegment>, hidden: bool) -> Vec<InkSegment> {
    if hidden { Vec::new() } else { visible }
}

/// How long ink stays at full strength: about the time from the pen moving
/// to the computer's stroke being on the tablet (the pen's way there, the
/// picture's way back).
pub(crate) fn hold_for(screen_ms: f32, network_ms: f32) -> Duration {
    if screen_ms.is_nan() || screen_ms <= 0.0 {
        return HOLD_UNMEASURED;
    }
    let ms = screen_ms + network_ms.max(0.0);
    Duration::from_secs_f32(ms / 1000.0).clamp(HOLD_MIN, HOLD_MAX)
}

/// The local ink of one pad. Call from the UI thread; nothing here blocks.
/// Holds the session weakly, as [`crate::pen::PenInput`] does.
#[derive(uniffi::Object)]
pub struct InkTrail {
    session: Weak<Session>,
    trail: Mutex<Trail>,
    enabled: AtomicBool,
}

impl std::fmt::Debug for InkTrail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("InkTrail")
    }
}

#[uniffi::export]
impl InkTrail {
    /// `enabled`: the user's choice (`Client::ink_preview`); when off,
    /// nothing is ever drawn.
    #[uniffi::constructor]
    pub fn new(session: Arc<Session>, enabled: bool) -> Arc<Self> {
        Arc::new(Self {
            session: Arc::downgrade(&session),
            trail: Mutex::new(Trail::default()),
            enabled: AtomicBool::new(enabled),
        })
    }

    /// Turns the ink on or off (off also removes what is shown).
    pub fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Ordering::Release);
        if !on {
            self.with(Trail::clear);
        }
    }

    /// The pen, touching, is at `x`, `y` (view units) with `pressure`.
    pub fn pen_to(&self, x: f32, y: f32, pressure: f32) {
        if self.enabled.load(Ordering::Acquire) {
            self.with(|t| t.pen_to(x, y, pressure, Instant::now()));
        }
    }

    /// The pen lifted.
    pub fn lift(&self) {
        self.with(Trail::lift);
    }

    /// Removes all ink at once (the picture moved under it).
    pub fn clear(&self) {
        self.with(Trail::clear);
    }

    /// The ink to draw now (none while [`Self::hidden`]). Call every frame
    /// while it isn't empty.
    pub fn visible(&self) -> Vec<InkSegment> {
        let hold = self.session.upgrade().map_or(HOLD_UNMEASURED, |s| {
            let latency = s.latency();
            hold_for(latency.total_ms, latency.network_ms)
        });
        let hidden = self.hidden();
        self.with(|t| shown(t.visible(Instant::now(), hold), hidden))
    }

    /// Whether no ink is drawn now because the computer's pen is on
    /// another tablet. The client hides its own prediction too.
    pub fn hidden(&self) -> bool {
        self.session.upgrade().is_some_and(|s| s.pen_elsewhere())
    }

    /// Whether nothing is left to draw (the client can stop its frame timer).
    pub fn is_empty(&self) -> bool {
        self.with(|t| t.is_empty())
    }
}

impl InkTrail {
    fn with<T>(&self, f: impl FnOnce(&mut Trail) -> T) -> T {
        let mut t = self
            .trail
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f(&mut t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn ink_stays_for_the_hold_then_fades_and_goes() {
        let start = Instant::now();
        let mut t = Trail::default();
        t.pen_to(0.0, 0.0, 0.5, start);
        t.pen_to(10.0, 0.0, 0.5, start);
        t.pen_to(20.0, 0.0, 0.5, start + 30 * MS);
        let hold = 50 * MS;

        let v = t.visible(start + 50 * MS, hold);
        assert_eq!(v.len(), 2);
        assert!(v.iter().all(|s| (s.alpha - 1.0).abs() < 1e-6), "{v:?}");

        // The first piece is halfway through its fade, the second still full.
        let v = t.visible(start + 70 * MS, hold);
        assert!((v[0].alpha - 0.5).abs() < 1e-3, "{v:?}");
        assert!((v[1].alpha - 1.0).abs() < 1e-6);

        // The pen still touching doesn't keep old ink: the trail is short.
        let v = t.visible(start + 95 * MS, hold);
        assert_eq!(v.len(), 1);
        assert_eq!(t.visible(start + 130 * MS, hold), []);
        assert!(t.is_empty());
    }

    #[test]
    fn a_new_stroke_does_not_join_the_last_one() {
        let now = Instant::now();
        let mut t = Trail::default();
        t.pen_to(0.0, 0.0, 1.0, now);
        t.pen_to(5.0, 5.0, 1.0, now);
        t.lift();
        t.pen_to(100.0, 100.0, 1.0, now);
        t.pen_to(105.0, 100.0, 1.0, now);
        let v = t.visible(now, 50 * MS);
        assert_eq!(v.len(), 2);
        assert!((v[1].x0 - 100.0).abs() < 1e-6, "{v:?}");
    }

    /// While the pen is on another tablet nothing is drawn, but the points
    /// are kept: when the pen comes back during the stroke, its trail shows
    /// with the age each piece has.
    #[test]
    fn ink_is_hidden_while_the_pen_is_elsewhere_and_kept_for_its_return() {
        let start = Instant::now();
        let hold = 50 * MS;
        let mut t = Trail::default();
        t.pen_to(0.0, 0.0, 0.5, start);
        t.pen_to(10.0, 0.0, 0.5, start);
        assert_eq!(shown(t.visible(start + 5 * MS, hold), true), []);
        t.pen_to(20.0, 0.0, 0.5, start + 10 * MS);
        let back = shown(t.visible(start + 20 * MS, hold), false);
        assert_eq!(back.len(), 2, "{back:?}");
        assert!(back.iter().all(|s| (s.alpha - 1.0).abs() < 1e-6));
        // Hidden pieces still run out: none is left for long.
        assert_eq!(shown(t.visible(start + 200 * MS, hold), true), []);
        assert!(t.is_empty());
    }

    #[test]
    fn the_hold_follows_the_measured_latency_within_bounds() {
        assert_eq!(hold_for(0.0, 0.0), HOLD_UNMEASURED);
        assert_eq!(hold_for(f32::NAN, 5.0), HOLD_UNMEASURED);
        assert_eq!(hold_for(34.0, 5.0).as_millis(), 39);
        assert_eq!(hold_for(5.0, 1.0), HOLD_MIN);
        assert_eq!(hold_for(900.0, 50.0), HOLD_MAX);
    }
}

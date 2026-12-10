//! Pinch as zoom scrolling, for systems where a synthesized pinch needs
//! undocumented events (macOS): the change in the two fingers' spread
//! becomes a scroll with a zoom modifier held, which most apps that zoom
//! understand (Ctrl + scroll in Krita, Inkscape, Rnote, GIMP). The modifier
//! is pressed and released as a key, as a person zooming with Ctrl and the
//! wheel would: apps that follow the keys rather than each scroll's flags
//! (Inkscape) would otherwise take it as held after the pinch, and zoom on
//! every scroll.

use ib_protocol::TouchPhase;

use crate::TouchPoint;

/// Scroll distance, in points, for the fingers' spread doubling.
pub const POINTS_PER_DOUBLING: f64 = 60.0;

/// What one touch frame of a pinch posts, in this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ZoomStep {
    /// Press the zoom modifier: the pinch's first zoom scroll follows.
    pub press: bool,
    /// Scroll this many points with the modifier held: positive when the
    /// fingers spread apart (zoom in), negative when they pinch together.
    pub scroll: i32,
    /// Release the modifier: the pinch ended.
    pub release: bool,
}

/// Follows one pinch through its touch frames.
#[derive(Debug, Default)]
pub struct PinchZoom {
    /// Distance between the two fingers in the last frame.
    spread: Option<f64>,
    /// The part of a point not scrolled yet.
    carry: f64,
    /// The zoom modifier is pressed.
    held: bool,
}

impl PinchZoom {
    /// What to post for one touch frame.
    pub fn frame(&mut self, frame: &[TouchPoint]) -> ZoomStep {
        let mut down = frame
            .iter()
            .filter(|p| matches!(p.phase, TouchPhase::Down | TouchPhase::Move));
        let (Some(a), Some(b)) = (down.next(), down.next()) else {
            return ZoomStep {
                release: self.end(),
                ..ZoomStep::default()
            };
        };
        let spread = f64::hypot(b.at.x - a.at.x, b.at.y - a.at.y).max(1.0);
        let zoom = self
            .spread
            .map_or(0.0, |before| POINTS_PER_DOUBLING * (spread / before).log2());
        self.spread = Some(spread);
        let total = self.carry + zoom;
        let whole = total.trunc();
        self.carry = total - whole;
        #[expect(
            clippy::cast_possible_truncation,
            reason = "a frame's zoom is a few hundred points at most"
        )]
        let scroll = whole as i32;
        let press = scroll != 0 && !self.held;
        self.held |= press;
        ZoomStep {
            press,
            scroll,
            release: false,
        }
    }

    /// Ends the pinch (also when the session ends in the middle of one):
    /// whether the modifier has to be released.
    pub fn end(&mut self) -> bool {
        self.spread = None;
        self.carry = 0.0;
        std::mem::take(&mut self.held)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ib_geometry::DesktopPoint;

    fn frame(spread: f64, phase: TouchPhase) -> Vec<TouchPoint> {
        [(0, 500.0 - spread / 2.0), (1, 500.0 + spread / 2.0)]
            .into_iter()
            .map(|(id, x)| TouchPoint {
                id,
                at: DesktopPoint { x, y: 300.0 },
                phase,
            })
            .collect()
    }

    #[test]
    fn spreading_zooms_in_and_pinching_zooms_out() {
        let mut pinch = PinchZoom::default();
        assert_eq!(
            pinch.frame(&frame(100.0, TouchPhase::Down)),
            ZoomStep::default()
        );
        let doubled = pinch.frame(&frame(200.0, TouchPhase::Move));
        assert_eq!(doubled.scroll, POINTS_PER_DOUBLING as i32);
        let halved = pinch.frame(&frame(100.0, TouchPhase::Move));
        assert_eq!(halved.scroll, -(POINTS_PER_DOUBLING as i32));
    }

    /// Inkscape took Ctrl as held after a pinch that only flagged its
    /// scrolls, and zoomed on every later scroll until Ctrl was pressed.
    #[test]
    fn the_modifier_is_pressed_before_the_first_zoom_and_released_at_the_lift() {
        let mut pinch = PinchZoom::default();
        let landed = pinch.frame(&frame(100.0, TouchPhase::Down));
        assert!(!landed.press, "nothing to zoom yet");
        let first = pinch.frame(&frame(200.0, TouchPhase::Move));
        assert!(first.press && !first.release, "{first:?}");
        let second = pinch.frame(&frame(100.0, TouchPhase::Move));
        assert!(!second.press && !second.release, "pressed once: {second:?}");
        let lift = pinch.frame(&frame(100.0, TouchPhase::Up));
        assert_eq!(
            lift,
            ZoomStep {
                release: true,
                ..ZoomStep::default()
            }
        );
    }

    #[test]
    fn a_pinch_that_never_zoomed_presses_nothing() {
        let mut pinch = PinchZoom::default();
        pinch.frame(&frame(100.0, TouchPhase::Down));
        let still = pinch.frame(&frame(100.2, TouchPhase::Move));
        assert_eq!(still, ZoomStep::default(), "less than a point");
        assert!(!pinch.frame(&frame(100.2, TouchPhase::Up)).release);
    }

    #[test]
    fn a_cancelled_pinch_releases_the_modifier() {
        let mut pinch = PinchZoom::default();
        pinch.frame(&frame(100.0, TouchPhase::Down));
        pinch.frame(&frame(300.0, TouchPhase::Move));
        assert!(pinch.frame(&frame(300.0, TouchPhase::Cancel)).release);
    }

    #[test]
    fn ending_the_session_mid_pinch_releases_the_modifier_once() {
        let mut pinch = PinchZoom::default();
        pinch.frame(&frame(100.0, TouchPhase::Down));
        pinch.frame(&frame(300.0, TouchPhase::Move));
        assert!(pinch.end());
        assert!(!pinch.end(), "already released");
    }

    #[test]
    fn a_lift_ends_the_pinch() {
        let mut pinch = PinchZoom::default();
        pinch.frame(&frame(100.0, TouchPhase::Down));
        pinch.frame(&frame(100.0, TouchPhase::Up));
        // The next pinch starts from its own spread, not the last one's.
        assert_eq!(
            pinch.frame(&frame(400.0, TouchPhase::Down)),
            ZoomStep::default()
        );
        assert_eq!(
            pinch.frame(&frame(400.0, TouchPhase::Move)),
            ZoomStep::default()
        );
    }

    #[test]
    fn one_finger_does_not_zoom() {
        let mut pinch = PinchZoom::default();
        let one = &frame(100.0, TouchPhase::Down)[..1];
        assert_eq!(pinch.frame(one), ZoomStep::default());
        assert_eq!(pinch.frame(one), ZoomStep::default());
    }
}

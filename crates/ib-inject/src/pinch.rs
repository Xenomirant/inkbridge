//! Pinch as zoom scrolling, for systems where a synthesized pinch needs
//! undocumented events (macOS): the change in the two fingers' spread
//! becomes a scroll with a zoom modifier held, which most apps that zoom
//! understand (Ctrl + scroll in Krita, Inkscape, Rnote, GIMP).

use ib_protocol::TouchPhase;

use crate::TouchPoint;

/// Scroll distance, in points, for the fingers' spread doubling.
pub const POINTS_PER_DOUBLING: f64 = 60.0;

/// Follows one pinch through its touch frames.
#[derive(Debug, Default)]
pub struct PinchZoom {
    /// Distance between the two fingers in the last frame.
    spread: Option<f64>,
}

impl PinchZoom {
    /// The zoom scroll, in points, for one touch frame: positive when the
    /// fingers spread apart (zoom in), negative when they pinch together.
    pub fn frame(&mut self, frame: &[TouchPoint]) -> f64 {
        let mut down = frame
            .iter()
            .filter(|p| matches!(p.phase, TouchPhase::Down | TouchPhase::Move));
        let (Some(a), Some(b)) = (down.next(), down.next()) else {
            self.spread = None;
            return 0.0;
        };
        let spread = f64::hypot(b.at.x - a.at.x, b.at.y - a.at.y).max(1.0);
        let zoom = self
            .spread
            .map_or(0.0, |before| POINTS_PER_DOUBLING * (spread / before).log2());
        self.spread = Some(spread);
        zoom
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
        assert!(pinch.frame(&frame(100.0, TouchPhase::Down)).abs() < f64::EPSILON);
        let doubled = pinch.frame(&frame(200.0, TouchPhase::Move));
        assert!((doubled - POINTS_PER_DOUBLING).abs() < 1e-9);
        let halved = pinch.frame(&frame(100.0, TouchPhase::Move));
        assert!((halved + POINTS_PER_DOUBLING).abs() < 1e-9);
    }

    #[test]
    fn a_lift_ends_the_pinch() {
        let mut pinch = PinchZoom::default();
        pinch.frame(&frame(100.0, TouchPhase::Down));
        assert!(pinch.frame(&frame(100.0, TouchPhase::Up)).abs() < f64::EPSILON);
        // The next pinch starts from its own spread, not the last one's.
        assert!(pinch.frame(&frame(400.0, TouchPhase::Down)).abs() < f64::EPSILON);
        assert!(pinch.frame(&frame(400.0, TouchPhase::Move)).abs() < f64::EPSILON);
    }

    #[test]
    fn one_finger_does_not_zoom() {
        let mut pinch = PinchZoom::default();
        let one = &frame(100.0, TouchPhase::Down)[..1];
        assert!(pinch.frame(one).abs() < f64::EPSILON);
        assert!(pinch.frame(one).abs() < f64::EPSILON);
    }
}

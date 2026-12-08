//! Which touch contact is the primary one, for systems that mark it
//! (Windows: `POINTER_FLAG_PRIMARY`). As on a real touchscreen, the primary
//! contact is the one that went down while no other was down; it stays
//! primary for its whole life, and once it lifts no contact is primary
//! until every finger is up. Apps take the primary contact as the mouse,
//! so it must never move to another finger mid-touch.

use ib_protocol::TouchPhase;

use crate::TouchPoint;

/// Follows the contacts of touch frames to mark the primary one.
#[derive(Debug, Default)]
pub struct PrimaryTouch {
    /// Contacts down after the last frame.
    down: Vec<u8>,
    primary: Option<u8>,
}

impl PrimaryTouch {
    /// Whether each contact of `frame` is the primary one. Its `Up` or
    /// `Cancel` still carries the mark.
    pub fn frame(&mut self, frame: &[TouchPoint]) -> Vec<bool> {
        let marks = frame
            .iter()
            .map(|p| {
                if !self.down.contains(&p.id)
                    && matches!(p.phase, TouchPhase::Down | TouchPhase::Move)
                {
                    // Contacts lifting in this frame still count as down,
                    // so a finger landing as another lifts is never primary.
                    if p.phase == TouchPhase::Down && self.down.is_empty() {
                        self.primary = Some(p.id);
                    }
                    self.down.push(p.id);
                }
                self.primary == Some(p.id)
            })
            .collect();
        for p in frame {
            if matches!(p.phase, TouchPhase::Up | TouchPhase::Cancel) {
                self.down.retain(|&id| id != p.id);
                if self.primary == Some(p.id) {
                    self.primary = None;
                }
            }
        }
        marks
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ib_geometry::DesktopPoint;

    fn frame(contacts: &[(u8, TouchPhase)]) -> Vec<TouchPoint> {
        contacts
            .iter()
            .map(|&(id, phase)| TouchPoint {
                id,
                at: DesktopPoint { x: 0.0, y: 0.0 },
                phase,
            })
            .collect()
    }

    use TouchPhase::{Cancel, Down, Move, Up};

    #[test]
    fn the_first_finger_down_stays_primary_and_no_other_takes_over() {
        let mut p = PrimaryTouch::default();
        assert_eq!(p.frame(&frame(&[(0, Down)])), [true]);
        assert_eq!(p.frame(&frame(&[(0, Move), (1, Down)])), [true, false]);
        // The primary lifts: its Up is still primary, the other never is.
        assert_eq!(p.frame(&frame(&[(0, Up), (1, Move)])), [true, false]);
        assert_eq!(p.frame(&frame(&[(1, Move)])), [false]);
        assert_eq!(p.frame(&frame(&[(1, Up)])), [false]);
        // Every finger up: the next one down is primary again.
        assert_eq!(p.frame(&frame(&[(1, Down)])), [true]);
    }

    #[test]
    fn a_finger_reusing_the_primary_id_is_not_primary_while_another_is_down() {
        let mut p = PrimaryTouch::default();
        assert_eq!(p.frame(&frame(&[(0, Down), (1, Down)])), [true, false]);
        assert_eq!(p.frame(&frame(&[(0, Up), (1, Move)])), [true, false]);
        assert_eq!(p.frame(&frame(&[(0, Down), (1, Move)])), [false, false]);
        assert_eq!(p.frame(&frame(&[(0, Move), (1, Up)])), [false, false]);
        assert_eq!(p.frame(&frame(&[(0, Up)])), [false]);
        assert_eq!(p.frame(&frame(&[(0, Down)])), [true]);
    }

    #[test]
    fn a_finger_landing_as_another_lifts_is_not_primary() {
        let mut p = PrimaryTouch::default();
        assert_eq!(p.frame(&frame(&[(0, Down)])), [true]);
        assert_eq!(p.frame(&frame(&[(0, Up), (1, Down)])), [true, false]);
        assert_eq!(p.frame(&frame(&[(1, Up)])), [false]);
    }

    #[test]
    fn cancelling_every_contact_ends_the_touch() {
        let mut p = PrimaryTouch::default();
        p.frame(&frame(&[(0, Down), (1, Down)]));
        assert_eq!(p.frame(&frame(&[(0, Cancel), (1, Cancel)])), [true, false]);
        assert_eq!(p.frame(&frame(&[(1, Down)])), [true]);
    }

    /// A contact whose `Down` never came (dropped before this sink saw
    /// it) is never primary, and still counts as down.
    #[test]
    fn a_contact_without_its_down_is_not_primary() {
        let mut p = PrimaryTouch::default();
        assert_eq!(p.frame(&frame(&[(0, Move)])), [false]);
        assert_eq!(p.frame(&frame(&[(0, Move), (1, Down)])), [false, false]);
        p.frame(&frame(&[(0, Up), (1, Up)]));
        assert_eq!(p.frame(&frame(&[(1, Down)])), [true]);
    }

    /// Frames re-sent to keep resting fingers alive change nothing.
    #[test]
    fn repeated_moves_keep_the_primary() {
        let mut p = PrimaryTouch::default();
        p.frame(&frame(&[(2, Down), (3, Down)]));
        for _ in 0..3 {
            assert_eq!(p.frame(&frame(&[(2, Move), (3, Move)])), [true, false]);
        }
    }
}

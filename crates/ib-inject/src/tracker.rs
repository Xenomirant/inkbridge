//! Platform-neutral pen state machine.
//!
//! OS pen APIs want explicit transitions (Windows: `DOWN`/`UP`/`UPDATE`
//! flags; macOS: proximity enter/leave + mouse down/up). [`PenTracker`] turns
//! the stream of per-sample states into those transitions, including the
//! two-step "lift, then leave range" when the pen leaves while touching.

use ib_protocol::PenState;

/// One OS-level pen event to emit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(clippy::struct_excessive_bools)]
pub struct Step {
    pub in_range: bool,
    pub in_contact: bool,
    /// Contact starts with this event.
    pub down: bool,
    /// Contact ends with this event.
    pub up: bool,
}

impl Step {
    /// Whether this step only updates the pen, its state unchanged (an
    /// `UPDATE` while it stays in range, touching or not: new place and
    /// readings), given whether the pen was in range before it. If the OS
    /// rejects such a step, its pen is still in the state the tracker
    /// thinks, with the previous readings: nothing needs undoing.
    #[must_use]
    pub fn moves_only(self, was_in_range: bool) -> bool {
        was_in_range && self.in_range && !self.down && !self.up
    }
}

/// What came of handing steps to the OS one by one, see [`inject_steps`].
#[cfg(any(windows, test))] // only the Windows sink injects step by step
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Injected<E> {
    /// Steps the OS took, from the first.
    pub accepted: usize,
    /// Whether the OS's pen is touching after the steps it took: what a
    /// resync after a rejection must undo, which the tracker (already at
    /// the state the steps lead to) can't tell.
    pub touching: bool,
    /// The rejection that stopped the steps, if one did.
    pub error: Option<E>,
}

/// Hands `steps` to the OS with `inject`, stopping at the first one it
/// rejects. `was_touching` is whether its pen touched before them.
#[cfg(any(windows, test))]
pub fn inject_steps<E>(
    was_touching: bool,
    steps: &[Step],
    mut inject: impl FnMut(Step) -> Result<(), E>,
) -> Injected<E> {
    let mut done = Injected {
        accepted: 0,
        touching: was_touching,
        error: None,
    };
    for &step in steps {
        if let Err(e) = inject(step) {
            done.error = Some(e);
            break;
        }
        done.accepted += 1;
        done.touching = step.in_contact;
    }
    done
}

#[derive(Debug, Default, Clone)]
pub struct PenTracker {
    in_range: bool,
    in_contact: bool,
}

impl PenTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn in_contact(&self) -> bool {
        self.in_contact
    }

    pub fn in_range(&self) -> bool {
        self.in_range
    }

    /// Steps needed to reach `state` (0–2 events).
    pub fn step(&mut self, state: PenState) -> Vec<Step> {
        let prev = (self.in_range, self.in_contact);
        let steps = match (state, prev.1) {
            (PenState::Contact, false) => vec![Step {
                in_range: true,
                in_contact: true,
                down: true,
                up: false,
            }],
            (PenState::Contact, true) => vec![Step {
                in_range: true,
                in_contact: true,
                ..Step::default()
            }],
            (PenState::Hover, true) => vec![Step {
                in_range: true,
                up: true,
                ..Step::default()
            }],
            (PenState::Hover, false) => vec![Step {
                in_range: true,
                ..Step::default()
            }],
            (PenState::OutOfRange, true) => vec![
                Step {
                    in_range: true,
                    up: true,
                    ..Step::default()
                },
                Step::default(), // leave range
            ],
            (PenState::OutOfRange, false) if prev.0 => vec![Step::default()],
            (PenState::OutOfRange, false) => vec![], // already out of range
        };
        if let Some(last) = steps.last() {
            self.in_range = last.in_range;
            self.in_contact = last.in_contact;
        }
        steps
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use PenState::{Contact, Hover, OutOfRange};

    fn run(states: &[PenState]) -> Vec<Step> {
        let mut t = PenTracker::new();
        states.iter().flat_map(|s| t.step(*s)).collect()
    }

    #[test]
    fn stroke_produces_exactly_one_down_and_one_up() {
        let steps = run(&[Hover, Contact, Contact, Contact, Hover, OutOfRange]);
        assert_eq!(steps.iter().filter(|s| s.down).count(), 1);
        assert_eq!(steps.iter().filter(|s| s.up).count(), 1);
        assert!(!steps.last().unwrap().in_range);
    }

    #[test]
    fn leaving_while_touching_lifts_first() {
        let steps = run(&[Contact, OutOfRange]);
        assert_eq!(steps.len(), 3);
        assert!(steps[1].up && steps[1].in_range);
        assert_eq!(steps[2], Step::default());
    }

    #[test]
    fn redundant_out_of_range_emits_nothing() {
        assert_eq!(run(&[OutOfRange, OutOfRange]), vec![]);
        assert_eq!(run(&[Hover, OutOfRange, OutOfRange]).len(), 2);
    }

    /// Each step of `states` with whether it only moved the pen.
    fn moves(states: &[PenState]) -> Vec<bool> {
        let mut t = PenTracker::new();
        let mut out = Vec::new();
        for s in states {
            let was_in_range = t.in_range();
            out.extend(t.step(*s).iter().map(|step| step.moves_only(was_in_range)));
        }
        out
    }

    #[test]
    fn moving_in_contact_or_hovering_only_moves() {
        // enter range, hover, down, contact, contact
        assert_eq!(
            moves(&[Hover, Hover, Contact, Contact, Contact]),
            vec![false, true, false, true, true]
        );
    }

    #[test]
    fn transitions_are_not_mere_moves() {
        // down at once; lift; lift and leave in two steps
        assert_eq!(moves(&[Contact, Hover]), vec![false, false]);
        assert_eq!(moves(&[Contact, OutOfRange]), vec![false, false, false]);
        assert_eq!(moves(&[Hover, OutOfRange]), vec![false, false]);
    }

    const UP: Step = Step {
        in_range: true,
        in_contact: false,
        down: false,
        up: true,
    };
    const DOWN: Step = Step {
        in_range: true,
        in_contact: true,
        down: true,
        up: false,
    };
    const LEAVE: Step = Step {
        in_range: false,
        in_contact: false,
        down: false,
        up: false,
    };

    /// Injects `steps`, the OS rejecting the one at `reject`.
    fn inject_rejecting(was_touching: bool, steps: &[Step], reject: usize) -> Injected<usize> {
        let mut at = 0;
        inject_steps(was_touching, steps, |_| {
            at += 1;
            if at - 1 == reject {
                Err(at - 1)
            } else {
                Ok(())
            }
        })
    }

    #[test]
    fn a_rejected_lift_leaves_the_os_pen_touching() {
        let r = inject_rejecting(true, &[UP], 0);
        assert_eq!((r.accepted, r.touching, r.error), (0, true, Some(0)));
        let r = inject_rejecting(true, &[UP, LEAVE], 0);
        assert_eq!((r.accepted, r.touching, r.error), (0, true, Some(0)));
    }

    #[test]
    fn a_rejected_down_leaves_the_os_pen_lifted() {
        let r = inject_rejecting(false, &[DOWN], 0);
        assert_eq!((r.accepted, r.touching, r.error), (0, false, Some(0)));
    }

    #[test]
    fn the_os_pen_follows_the_steps_it_took() {
        let r = inject_rejecting(true, &[UP, LEAVE], 1);
        assert_eq!((r.accepted, r.touching, r.error), (1, false, Some(1)));
        let r = inject_rejecting(false, &[DOWN], 9);
        assert_eq!((r.accepted, r.touching, r.error), (1, true, None));
    }

    #[test]
    fn touching_without_hover_still_goes_down() {
        let steps = run(&[Contact]);
        assert!(steps[0].down && steps[0].in_contact && steps[0].in_range);
    }
}

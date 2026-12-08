//! Which authenticated tablet gets a session: the take-over rule of
//! ADR-0013 and ADR-0014 as one function, without I/O.
//!
//! While there is room, a tablet starts its session next to those running.
//! When the host is full, a tablet whose user asked for the computer takes
//! the place of the session whose pen was used longest ago, and a
//! connection an app made on its own is refused, so two tablets can't push
//! each other out in a loop. The same tablet connecting again always
//! replaces its own session: that one is dead or moving onto the cable.

use std::time::Instant;

use ib_transport::Fingerprint;

/// A tablet in session, as admission sees it.
#[derive(Debug, Clone, Copy)]
pub(super) struct SessionInfo {
    pub fingerprint: Fingerprint,
    /// When its session started.
    pub started: Instant,
    /// When its pen was last used, `None` if not yet.
    pub last_pen: Option<Instant>,
}

/// An authenticated tablet that wants a session.
#[derive(Debug, Clone, Copy)]
pub(super) struct Newcomer {
    pub fingerprint: Fingerprint,
    /// Its user asked for this connection: tapped the computer, scanned
    /// its code, or answered `InUse` with `TakeOver`.
    pub explicit: bool,
    /// It can still be asked whether it takes over: its app speaks
    /// protocol 0.6 or later and wasn't asked in this connection.
    pub can_ask: bool,
    /// The tablet it was told it would take over (`InUse`), if it was:
    /// that one goes if it still runs, even if another pen was used longer
    /// ago since.
    pub named: Option<Fingerprint>,
}

/// What the host does with a [`Newcomer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Admission {
    /// Start its session; the sessions running go on.
    Start,
    /// End the session of this tablet first, then start the newcomer's.
    /// The newcomer itself if it connected again.
    Replace(Fingerprint),
    /// No session for it.
    Refuse(Refusal),
}

/// Why a [`Newcomer`] gets no session, and what it is told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Refusal {
    /// Told who is using the computer (`InUse`): the tablet whose session
    /// it would take over. If it answers `TakeOver`, it is admitted again
    /// as explicit, naming that tablet.
    InUse(Fingerprint),
    /// Turned away as `Busy`: its app can't be asked (before protocol
    /// 0.6), or it was asked already.
    Busy,
}

/// Places `newcomer` among the `sessions` running, of which the host runs
/// at most `max_sessions` (at least one).
pub(super) fn admit(
    sessions: &[SessionInfo],
    newcomer: &Newcomer,
    max_sessions: usize,
) -> Admission {
    if sessions
        .iter()
        .any(|s| s.fingerprint == newcomer.fingerprint)
    {
        return Admission::Replace(newcomer.fingerprint);
    }
    if sessions.len() < max_sessions.max(1) {
        return Admission::Start;
    }
    // The pen used longest ago (a pen not used yet before any), then the
    // oldest session. `None` orders before every `Some`.
    let Some(lru) = sessions.iter().min_by_key(|s| (s.last_pen, s.started)) else {
        return Admission::Start;
    };
    if newcomer.explicit {
        let named = newcomer
            .named
            .filter(|n| sessions.iter().any(|s| s.fingerprint == *n));
        Admission::Replace(named.unwrap_or(lru.fingerprint))
    } else if newcomer.can_ask {
        Admission::Refuse(Refusal::InUse(lru.fingerprint))
    } else {
        Admission::Refuse(Refusal::Busy)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn tablet(n: u8) -> Fingerprint {
        Fingerprint([n; 32])
    }

    /// Tablets `(n, started, pen)` in session since `started` s, their pens
    /// last used at `pen` s, both after the same start.
    fn sessions(list: &[(u8, u64, Option<u64>)]) -> Vec<SessionInfo> {
        let t0 = Instant::now();
        list.iter()
            .map(|&(n, started, pen)| SessionInfo {
                fingerprint: tablet(n),
                started: t0 + Duration::from_secs(started),
                last_pen: pen.map(|p| t0 + Duration::from_secs(p)),
            })
            .collect()
    }

    fn explicit(n: u8) -> Newcomer {
        Newcomer {
            fingerprint: tablet(n),
            explicit: true,
            can_ask: false,
            named: None,
        }
    }

    /// A connection its app made on its own, from an app that can be asked.
    fn automatic(n: u8) -> Newcomer {
        Newcomer {
            fingerprint: tablet(n),
            explicit: false,
            can_ask: true,
            named: None,
        }
    }

    /// An app before protocol 0.6, or one asked already.
    fn unaskable(n: u8) -> Newcomer {
        Newcomer {
            fingerprint: tablet(n),
            explicit: false,
            can_ask: false,
            named: None,
        }
    }

    // One session (ADR-0013).

    #[test]
    fn a_free_host_starts_any_tablet() {
        for newcomer in [explicit(1), automatic(1), unaskable(1)] {
            assert_eq!(admit(&[], &newcomer, 1), Admission::Start);
        }
    }

    #[test]
    fn the_same_tablet_replaces_its_own_session() {
        let running = sessions(&[(1, 0, Some(5))]);
        for newcomer in [explicit(1), automatic(1), unaskable(1)] {
            assert_eq!(admit(&running, &newcomer, 1), Admission::Replace(tablet(1)));
        }
    }

    #[test]
    fn a_tablet_whose_user_asks_takes_over() {
        let running = sessions(&[(1, 0, Some(5))]);
        assert_eq!(
            admit(&running, &explicit(2), 1),
            Admission::Replace(tablet(1))
        );
    }

    #[test]
    fn an_automatic_connection_is_told_who_is_in_session() {
        let running = sessions(&[(1, 0, None)]);
        assert_eq!(
            admit(&running, &automatic(2), 1),
            Admission::Refuse(Refusal::InUse(tablet(1)))
        );
    }

    #[test]
    fn a_tablet_that_cannot_be_asked_is_busy() {
        let running = sessions(&[(1, 0, None)]);
        assert_eq!(
            admit(&running, &unaskable(2), 1),
            Admission::Refuse(Refusal::Busy)
        );
    }

    #[test]
    fn no_limit_below_one() {
        assert_eq!(admit(&[], &automatic(1), 0), Admission::Start);
        let running = sessions(&[(1, 0, None)]);
        assert_eq!(
            admit(&running, &explicit(2), 0),
            Admission::Replace(tablet(1))
        );
        assert_eq!(
            admit(&running, &automatic(2), 0),
            Admission::Refuse(Refusal::InUse(tablet(1)))
        );
    }

    // Two sessions (ADR-0014).

    #[test]
    fn with_room_any_tablet_starts_beside_the_other() {
        let running = sessions(&[(1, 0, Some(5))]);
        for newcomer in [explicit(2), automatic(2), unaskable(2)] {
            assert_eq!(admit(&running, &newcomer, 2), Admission::Start);
        }
    }

    #[test]
    fn with_room_the_same_tablet_still_replaces_its_own_session() {
        let running = sessions(&[(1, 0, Some(5))]);
        assert_eq!(
            admit(&running, &automatic(1), 2),
            Admission::Replace(tablet(1))
        );
    }

    #[test]
    fn when_full_the_pen_used_longest_ago_goes() {
        // Tablet 1 started first but drew last.
        let running = sessions(&[(1, 0, Some(30)), (2, 10, Some(20))]);
        assert_eq!(
            admit(&running, &explicit(3), 2),
            Admission::Replace(tablet(2))
        );
    }

    #[test]
    fn a_pen_not_used_yet_goes_before_a_used_one() {
        let running = sessions(&[(1, 0, Some(1)), (2, 10, None)]);
        assert_eq!(
            admit(&running, &explicit(3), 2),
            Admission::Replace(tablet(2))
        );
    }

    #[test]
    fn on_a_tie_the_oldest_session_goes() {
        for running in [
            sessions(&[(1, 10, Some(20)), (2, 0, Some(20))]),
            sessions(&[(1, 10, None), (2, 0, None)]),
        ] {
            assert_eq!(
                admit(&running, &explicit(3), 2),
                Admission::Replace(tablet(2))
            );
        }
    }

    #[test]
    fn when_full_the_same_tablet_replaces_its_own_not_the_oldest() {
        let running = sessions(&[(1, 0, None), (2, 10, Some(20))]);
        assert_eq!(
            admit(&running, &automatic(2), 2),
            Admission::Replace(tablet(2))
        );
        assert_eq!(
            admit(&running, &explicit(2), 2),
            Admission::Replace(tablet(2))
        );
    }

    #[test]
    fn when_full_an_automatic_connection_is_refused() {
        let running = sessions(&[(1, 0, Some(30)), (2, 10, Some(20))]);
        assert_eq!(
            admit(&running, &automatic(3), 2),
            Admission::Refuse(Refusal::InUse(tablet(2)))
        );
        assert_eq!(
            admit(&running, &unaskable(3), 2),
            Admission::Refuse(Refusal::Busy)
        );
    }

    // Three sessions.

    #[test]
    fn three_tablets_fit_a_limit_of_three() {
        let running = sessions(&[(1, 0, Some(5)), (2, 1, None)]);
        assert_eq!(admit(&running, &automatic(3), 3), Admission::Start);
    }

    #[test]
    fn of_three_the_pen_used_longest_ago_goes() {
        let running = sessions(&[(1, 0, Some(50)), (2, 10, Some(15)), (3, 20, Some(40))]);
        assert_eq!(
            admit(&running, &explicit(4), 3),
            Admission::Replace(tablet(2))
        );
        assert_eq!(
            admit(&running, &automatic(4), 3),
            Admission::Refuse(Refusal::InUse(tablet(2)))
        );
        assert_eq!(
            admit(&running, &unaskable(4), 3),
            Admission::Refuse(Refusal::Busy)
        );
    }

    #[test]
    fn of_three_unused_pens_the_oldest_session_goes() {
        let running = sessions(&[(1, 10, None), (2, 5, None), (3, 20, Some(25))]);
        assert_eq!(
            admit(&running, &explicit(4), 3),
            Admission::Replace(tablet(2))
        );
    }

    /// The user agreed to take over the tablet named in `InUse`: that one
    /// goes, even if another pen was used longer ago since; if it left
    /// meanwhile, the pen used longest ago goes.
    #[test]
    fn the_tablet_named_to_the_user_goes() {
        // Tablet 1 was named; tablet 2's pen has been idle longer since.
        let running = sessions(&[(1, 0, Some(30)), (2, 10, Some(20))]);
        let agreed = Newcomer {
            named: Some(tablet(1)),
            ..explicit(3)
        };
        assert_eq!(admit(&running, &agreed, 2), Admission::Replace(tablet(1)));
        let gone = Newcomer {
            named: Some(tablet(9)),
            ..explicit(3)
        };
        assert_eq!(admit(&running, &gone, 2), Admission::Replace(tablet(2)));
    }

    #[test]
    fn of_three_the_same_tablet_replaces_its_own() {
        let running = sessions(&[(1, 0, None), (2, 10, Some(15)), (3, 20, Some(40))]);
        assert_eq!(
            admit(&running, &automatic(3), 3),
            Admission::Replace(tablet(3))
        );
    }

    #[test]
    fn more_sessions_than_the_limit_still_make_room_for_one() {
        // The limit was lowered while three ran: one takes the place of one.
        let running = sessions(&[(1, 0, Some(50)), (2, 10, Some(15)), (3, 20, Some(40))]);
        assert_eq!(
            admit(&running, &explicit(4), 2),
            Admission::Replace(tablet(2))
        );
    }
}

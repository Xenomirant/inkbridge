//! An idle tablet streams at a lower frame rate (ADR-0014, decision 8).
//!
//! While another tablet's pen is in use, a tablet whose own pen hasn't
//! touched or hovered for [`IDLE_AFTER`] gets at most [`IDLE_FPS`] frames a
//! second, so the tablet being drawn on keeps the encoder nearly to itself.
//! Its first touch or hover brings the full rate back with the next frame.
//! With one session nothing changes.
//!
//! The pen path only notes the time: a session's datagram task, after a
//! batch went to the pen thread, writes two atomics. The video thread reads
//! them before each frame. Times are microseconds of [`ib_clock::now_us`],
//! passed in, so tests run on fake time.
//!
//! The values here ([`IDLE_AFTER`], [`IDLE_FPS`], and what counts as use in
//! [`counts_as_use`]) are provisional: the maintainer has not chosen them
//! yet.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use ib_protocol::{PenSample, PenState};

/// A tablet whose pen hasn't touched or hovered for this long is idle.
/// Provisional (see the module docs).
///
/// Long enough for the pauses of drawing on one tablet (the pen leaves
/// range between strokes, the user looks at what was drawn), so its
/// picture doesn't drop to the lower rate while it is in use. Short enough
/// that the tablet the user just left frees the encoder soon after the
/// other one is picked up. Coming back costs nothing either way: the
/// first hover restores the full rate at once.
pub const IDLE_AFTER: Duration = Duration::from_secs(3);

/// The frame rate of an idle tablet's picture: half the full rate, smooth
/// enough to follow what the other tablet draws. Provisional (see the
/// module docs).
pub const IDLE_FPS: u16 = 30;

/// Whether a pen batch counts as its tablet's use: any sample touching or
/// hovering, also when the pen thread doesn't give that tablet the pen.
/// Finger gestures don't come here, so they don't count. Provisional (see
/// the module docs).
pub fn counts_as_use(samples: &[PenSample]) -> bool {
    samples.iter().any(|s| s.state != PenState::OutOfRange)
}

/// The pen use of every session on a host.
#[derive(Debug)]
pub struct PenActivity {
    /// When any session's pen last touched or hovered, plus one (0: not
    /// yet).
    last_us: AtomicU64,
    /// The sessions running ([`TabletActivity`]s alive).
    sessions: AtomicUsize,
    /// [`IDLE_AFTER`], shorter in tests.
    idle_after_us: AtomicU64,
}

impl Default for PenActivity {
    fn default() -> Self {
        Self {
            last_us: AtomicU64::new(0),
            sessions: AtomicUsize::new(0),
            idle_after_us: AtomicU64::new(duration_us(IDLE_AFTER)),
        }
    }
}

fn duration_us(d: Duration) -> u64 {
    u64::try_from(d.as_micros()).unwrap_or(u64::MAX)
}

impl PenActivity {
    /// A tablet is idle after `after` instead of [`IDLE_AFTER`] (tests).
    pub fn set_idle_after(&self, after: Duration) {
        self.idle_after_us
            .store(duration_us(after), Ordering::Relaxed);
    }

    /// Whether any session's pen touched or hovered yet (tests).
    #[cfg(test)]
    pub fn used_yet(&self) -> bool {
        self.last_us.load(Ordering::Acquire) != 0
    }

    /// The pen use of a session that starts at `now_us`. It counts as
    /// running while the returned value lives.
    pub fn join(self: &Arc<Self>, now_us: u64) -> TabletActivity {
        self.sessions.fetch_add(1, Ordering::Relaxed);
        TabletActivity {
            host: Arc::clone(self),
            last_us: AtomicU64::new(now_us),
        }
    }
}

/// The pen use of one session.
#[derive(Debug)]
pub struct TabletActivity {
    host: Arc<PenActivity>,
    /// When its pen last touched or hovered, or else when the session
    /// started.
    last_us: AtomicU64,
}

impl TabletActivity {
    /// Its pen touched or hovered at `now_us`.
    pub fn used(&self, now_us: u64) {
        self.last_us.fetch_max(now_us, Ordering::Relaxed);
        // Release: whoever sees this time sees the store above too, so a
        // tablet's own use never counts as another tablet's (see `idle`).
        self.host
            .last_us
            .fetch_max(now_us.saturating_add(1), Ordering::Release);
    }

    /// Whether its picture is held to [`IDLE_FPS`] at `now_us`: another
    /// session runs, another tablet's pen touched or hovered within
    /// [`IDLE_AFTER`], and its own didn't.
    pub fn idle(&self, now_us: u64) -> bool {
        let host = &self.host;
        if host.sessions.load(Ordering::Relaxed) < 2 {
            return false;
        }
        let after = host.idle_after_us.load(Ordering::Relaxed);
        // The host's time first: once it shows this tablet's own use, the
        // tablet's time shows it too.
        let any = host.last_us.load(Ordering::Acquire);
        let own = self.last_us.load(Ordering::Relaxed);
        if now_us.saturating_sub(own) < after {
            return false;
        }
        // This tablet's pen rests, so a use within `after` was another's.
        any != 0 && now_us.saturating_sub(any - 1) < after
    }
}

impl Drop for TabletActivity {
    fn drop(&mut self) {
        self.host.sessions.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: u64 = 1_000_000;

    /// A tablet alone is never idle, however long its pen rests.
    #[test]
    fn a_single_session_is_never_idle() {
        let host = Arc::new(PenActivity::default());
        let alone = host.join(0);
        assert!(!alone.idle(60 * S));
        alone.used(60 * S);
        assert!(!alone.idle(120 * S));
    }

    /// While the other tablet draws, the one whose pen rests is idle once
    /// [`IDLE_AFTER`] passed since its session started or its pen was last
    /// used. The one drawing never is.
    #[test]
    fn the_tablet_whose_pen_rests_is_idle_while_the_other_draws() {
        let host = Arc::new(PenActivity::default());
        let resting = host.join(0);
        let drawing = host.join(0);
        assert!(!resting.idle(10 * S), "no pen used yet");
        drawing.used(9 * S);
        assert!(resting.idle(10 * S));
        assert!(!drawing.idle(10 * S));
        // Its pen was used 2 s ago: not idle yet.
        resting.used(8 * S);
        assert!(!resting.idle(10 * S));
        assert!(resting.idle(11 * S + 1));
    }

    /// Its first touch or hover ends it at once.
    #[test]
    fn its_first_touch_or_hover_ends_it_at_once() {
        let host = Arc::new(PenActivity::default());
        let resting = host.join(0);
        let drawing = host.join(0);
        drawing.used(10 * S);
        assert!(resting.idle(10 * S));
        resting.used(10 * S + 1);
        assert!(!resting.idle(10 * S + 1));
        resting.used(12 * S);
        assert!(
            drawing.idle(13 * S),
            "the other is idle once it rests in turn"
        );
    }

    /// Once the other tablet's pen rests too, or the other session ends,
    /// neither is held back.
    #[test]
    fn nobody_is_idle_without_another_pen_in_use() {
        let host = Arc::new(PenActivity::default());
        let resting = host.join(0);
        let drawing = host.join(0);
        drawing.used(10 * S);
        assert!(resting.idle(12 * S));
        assert!(!resting.idle(13 * S), "the other pen rests too");
        drawing.used(14 * S);
        assert!(resting.idle(14 * S));
        drop(drawing);
        assert!(!resting.idle(14 * S), "alone again");
    }

    /// A touching or hovering sample counts as use, a pen out of range
    /// doesn't.
    #[test]
    fn touching_or_hovering_counts_as_use() {
        let sample = |state| PenSample {
            state,
            ..PenSample::default()
        };
        assert!(counts_as_use(&[sample(PenState::Hover)]));
        assert!(counts_as_use(&[
            sample(PenState::OutOfRange),
            sample(PenState::Contact)
        ]));
        assert!(!counts_as_use(&[sample(PenState::OutOfRange)]));
        assert!(!counts_as_use(&[]));
    }

    #[test]
    fn the_idle_time_can_be_shortened() {
        let host = Arc::new(PenActivity::default());
        host.set_idle_after(Duration::from_millis(100));
        let resting = host.join(0);
        let drawing = host.join(0);
        drawing.used(S);
        assert!(resting.idle(S));
        assert!(!resting.idle(S + 100_000), "the other's use is old too");
    }
}

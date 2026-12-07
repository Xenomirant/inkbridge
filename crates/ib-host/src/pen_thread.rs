//! Dedicated pen-injection thread.
//!
//! Owns the [`PenSink`] and the [`PenStream`] reassembler. Inputs arrive over
//! a channel from the async network tasks; each sample is mapped to desktop
//! coordinates and injected immediately.

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread::JoinHandle;
use std::time::Duration;

use ib_geometry::{DesktopPoint, Region, Rotation, to_desktop};
use ib_inject::{InjectError, PenSink, TouchPoint};
use ib_protocol::{PenBatch, PenSample, TouchContact};
use ib_session::PenStream;

use crate::problems::{ProblemKind, Problems};
use crate::scroll::ScrollEngine;
use crate::touch::{TouchMapper, TouchMapping};

/// How often resting fingers are re-sent so the OS keeps them down (µs).
const TOUCH_KEEPALIVE_US: u64 = 50_000;

/// Inertia tick interval (~120 Hz, µs): smooth regardless of the network.
const FLING_TICK_US: u64 = 8_000;

#[derive(Debug)]
pub enum PenInput {
    Batch(PenBatch),
    Transition(PenSample),
    SetRegion(Region),
    /// The tablet now shows another display (the capture backend's id).
    SetDisplay(u64, Region),
    /// Multi-finger gesture frame.
    Touch(Vec<TouchContact>),
    /// How finger gestures map to the desktop (per session: absolute when the
    /// tablet shows the screen, anchored at the cursor otherwise).
    SetTouchMapping(TouchMapping),
    /// Two-finger scroll movement (see `ControlMessage::Scroll`).
    Scroll {
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
        t_us: u64,
        end: bool,
    },
    /// Text typed on the tablet's keyboard.
    Text(String),
    /// A key or shortcut from the tablet.
    Key(ib_protocol::Key, ib_protocol::Modifiers),
    /// The tablet disconnected: release the pen and reset sequence state.
    Disconnected,
    Shutdown,
}

pub type SinkFactory = Box<dyn FnOnce() -> Result<Box<dyn PenSink>, InjectError> + Send>;

/// Starts the pen thread. The sink is created **on** the thread, so
/// backends with thread affinity are safe. A backend that can't be used
/// (or isn't allowed to post input) is raised in `problems`.
pub fn spawn(
    make_sink: SinkFactory,
    region: Region,
    problems: Problems,
) -> std::io::Result<(Sender<PenInput>, JoinHandle<()>)> {
    let (tx, rx) = channel();
    let handle = std::thread::Builder::new()
        .name("inkbridge-pen".into())
        .spawn(move || {
            crate::platform::raise_thread_priority();
            match make_sink() {
                Ok(sink) => run(sink, region, &rx, problems),
                Err(e) => {
                    tracing::error!("pen injection unavailable: {e}");
                    problems.pen_failed(&e);
                }
            }
        })?;
    Ok((tx, handle))
}

fn run(sink: Box<dyn PenSink>, region: Region, rx: &Receiver<PenInput>, problems: Problems) {
    tracing::info!(backend = sink.name(), ?region, "pen thread ready");
    let mut t = PenThread::new(sink, region, problems);
    event_loop(&mut t, ib_clock::now_us, |deadline_us| match deadline_us {
        Some(due) => rx.recv_timeout(Duration::from_micros(
            due.saturating_sub(ib_clock::now_us()),
        )),
        None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
    });
    let _ = t.sink.release();
}

/// The pen thread's loop. `recv` waits for the next input until the given
/// host deadline (µs, `None`: no deadline) and `now_us` reads the host clock.
/// Both are injected so tests can run the loop on a simulated clock.
///
/// Inputs are handled the moment they arrive. Periodic work (inertia ticks,
/// touch keep-alives) runs when its deadline passes, also while inputs keep
/// arriving faster than its interval.
fn event_loop(
    t: &mut PenThread,
    now_us: impl Fn() -> u64,
    mut recv: impl FnMut(Option<u64>) -> Result<PenInput, RecvTimeoutError>,
) {
    loop {
        match recv(t.next_deadline_us()) {
            Ok(PenInput::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
            Ok(input) => t.handle(input, now_us()),
            Err(RecvTimeoutError::Timeout) => {}
        }
        t.run_due(now_us());
    }
}

/// State owned by the pen thread.
struct PenThread {
    sink: Box<dyn PenSink>,
    region: Region,
    stream: PenStream,
    touch: TouchMapper,
    mapping: TouchMapping,
    /// Where the pen last was (pointer position).
    pointer: DesktopPoint,
    scroll: ScrollEngine,
    /// A two-finger scroll is in progress (between first message and `end`).
    scrolling: bool,
    /// Scroll events were injected and the sink hasn't been told the
    /// gesture ended (fingers up and inertia over).
    scroll_open: bool,
    /// Host time (µs) of the next inertia tick, while flinging.
    fling_due_us: u64,
    /// Host time (µs) the fingers were last sent to the sink.
    last_touch_us: u64,
    /// Where a pen backend that stops working is reported.
    problems: Problems,
    /// The last pen sample failed: one that goes through clears the
    /// problem. A flag, so samples that go through cost nothing more.
    failing: bool,
}

impl PenThread {
    fn new(sink: Box<dyn PenSink>, region: Region, problems: Problems) -> Self {
        Self {
            sink,
            region,
            stream: PenStream::new(),
            // Pen-only sessions show no image on the tablet: anchor at the cursor.
            touch: TouchMapper::new(TouchMapping::AnchoredAtPointer),
            mapping: TouchMapping::AnchoredAtPointer,
            pointer: DesktopPoint {
                x: f64::from(region.x),
                y: f64::from(region.y),
            },
            scroll: ScrollEngine::new(),
            scrolling: false,
            scroll_open: false,
            fling_due_us: 0,
            last_touch_us: 0,
            problems,
            failing: false,
        }
    }

    /// Handles one input at host time `now_us`.
    fn handle(&mut self, input: PenInput, now_us: u64) {
        match input {
            PenInput::Batch(batch) => {
                for s in self.stream.on_batch(batch) {
                    self.pen(s);
                }
            }
            PenInput::Transition(t) => {
                if let Some(s) = self.stream.on_transition(t) {
                    self.pen(s);
                }
            }
            PenInput::SetRegion(r) => self.region = r,
            PenInput::SetDisplay(id, bounds) => {
                // Nothing may stay pressed on the display we leave.
                self.cancel_gestures();
                let _ = self.sink.release();
                self.sink.set_display(id, bounds);
            }
            PenInput::SetTouchMapping(m) => {
                self.cancel_gestures();
                self.mapping = m;
                self.touch = TouchMapper::new(m);
            }
            PenInput::Touch(contacts) => {
                let contacts: Vec<TouchContact> = contacts
                    .into_iter()
                    .filter(|c| c.x.is_finite() && c.y.is_finite())
                    .map(|c| TouchContact {
                        x: c.x.clamp(0.0, 1.0),
                        y: c.y.clamp(0.0, 1.0),
                        ..c
                    })
                    .collect();
                let frame = self.touch.map(&contacts, self.region, self.pointer);
                self.inject_touch(&frame);
                self.last_touch_us = now_us;
            }
            PenInput::Scroll {
                x,
                y,
                dx,
                dy,
                t_us,
                end,
            } => self.on_scroll(x, y, dx, dy, t_us, end, now_us),
            PenInput::Text(text) => {
                // Content isn't logged; it is what the user types.
                tracing::debug!(chars = text.chars().count(), "typing text from the tablet");
                if let Err(e) = self.sink.keys().map_or_else(
                    || Err(InjectError::unsupported("typing")),
                    |k| k.type_text(&text),
                ) {
                    tracing::warn!("{e}");
                }
            }
            PenInput::Key(key, modifiers) => {
                tracing::debug!(?key, ?modifiers, "key from the tablet");
                if let Err(e) = self.sink.keys().map_or_else(
                    || Err(InjectError::unsupported("keys")),
                    |k| k.key(key, modifiers),
                ) {
                    tracing::warn!("{e}");
                }
            }
            PenInput::Disconnected => {
                self.cancel_gestures();
                if self.stream.release().is_some()
                    && let Err(e) = self.sink.release()
                {
                    tracing::warn!("{e}");
                }
                self.stream = PenStream::new();
            }
            PenInput::Shutdown => {}
        }
    }

    /// Host time (µs) the next periodic job is due, if any is pending.
    fn next_deadline_us(&self) -> Option<u64> {
        let fling = self.scroll.is_flinging().then_some(self.fling_due_us);
        let keep_alive = self
            .touch
            .keep_alive()
            .map(|_| self.last_touch_us.saturating_add(TOUCH_KEEPALIVE_US));
        fling.into_iter().chain(keep_alive).min()
    }

    /// Runs the periodic jobs due at host time `now_us`: advances inertia and
    /// keeps resting fingers down.
    fn run_due(&mut self, now_us: u64) {
        if self.scroll.is_flinging() && now_us >= self.fling_due_us {
            let (dx, dy) = self.scroll.tick(now_us);
            self.inject_scroll(dx, dy);
            self.finish_scroll_if_over();
            self.fling_due_us = now_us.saturating_add(FLING_TICK_US);
        }
        if now_us >= self.last_touch_us.saturating_add(TOUCH_KEEPALIVE_US)
            && let Some(frame) = self.touch.keep_alive()
        {
            let frame = frame.to_vec();
            self.inject_touch(&frame);
            self.last_touch_us = now_us;
        }
    }

    fn pen(&mut self, s: PenSample) {
        if s.state == ib_protocol::PenState::Contact {
            self.scroll.stop(); // writing stops any inertia at once
            self.finish_scroll_if_over();
        }
        let (at, result) = emit(&mut self.sink, s, self.region);
        self.pointer = at;
        match result {
            Ok(()) if self.failing => {
                self.failing = false;
                self.problems.clear(ProblemKind::PenInjection);
            }
            Ok(()) => {}
            Err(e) => {
                tracing::warn!("{e}");
                self.failing = self.problems.pen_failed(&e);
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the fields of PenInput::Scroll plus the host time"
    )]
    fn on_scroll(&mut self, x: f32, y: f32, dx: f32, dy: f32, t_us: u64, end: bool, now_us: u64) {
        if ![x, y, dx, dy].iter().all(|v| v.is_finite()) {
            return;
        }
        if !self.scrolling {
            self.scrolling = true;
            self.scroll.stop();
            // Scroll the window under the fingers (when the tablet shows the
            // screen); pen-only sessions scroll where the cursor already is.
            if self.mapping == TouchMapping::Absolute {
                let at = to_desktop(
                    self.region,
                    Rotation::None,
                    x.clamp(0.0, 1.0),
                    y.clamp(0.0, 1.0),
                );
                if let Err(e) = self.sink.pointer().map_or(Ok(()), |p| p.move_pointer(at)) {
                    tracing::debug!("{e}");
                }
            }
        }
        let px = (
            f64::from(dx) * f64::from(self.region.width),
            f64::from(dy) * f64::from(self.region.height),
        );
        let (sx, sy) = self.scroll.on_move(px.0, px.1, t_us);
        self.inject_scroll(sx, sy);
        if end {
            self.scrolling = false;
            self.scroll.on_end(t_us, now_us);
            self.fling_due_us = now_us.saturating_add(FLING_TICK_US);
            self.finish_scroll_if_over();
        }
    }

    fn inject_scroll(&mut self, dx: f64, dy: f64) {
        if dx == 0.0 && dy == 0.0 {
            return;
        }
        match self.sink.pointer().map_or_else(
            || Err(InjectError::unsupported("scrolling")),
            |p| p.scroll(dx, dy),
        ) {
            Ok(()) => self.scroll_open = true,
            Err(e) => tracing::debug!("{e}"),
        }
    }

    /// Tells the sink the scroll gesture ended, once the fingers are up and
    /// inertia has stopped.
    fn finish_scroll_if_over(&mut self) {
        if self.scroll_open && !self.scrolling && !self.scroll.is_flinging() {
            self.scroll_open = false;
            if let Err(e) = self
                .sink
                .pointer()
                .map_or(Ok(()), ib_inject::PointerSink::scroll_end)
            {
                tracing::debug!("{e}");
            }
        }
    }

    fn inject_touch(&mut self, frame: &[TouchPoint]) {
        if let Err(e) = self.sink.pointer().map_or_else(
            || Err(InjectError::unsupported("touch")),
            |p| p.touch(frame),
        ) {
            tracing::debug!("{e}");
        }
    }

    fn cancel_gestures(&mut self) {
        let cancelled = self.touch.cancel();
        if !cancelled.is_empty() {
            self.inject_touch(&cancelled);
        }
        self.scroll.stop();
        self.scrolling = false;
        self.finish_scroll_if_over();
    }
}

/// Injects one pen sample; returns where it landed (the pointer position)
/// and whether the sink took it.
fn emit(
    sink: &mut Box<dyn PenSink>,
    s: PenSample,
    region: Region,
) -> (DesktopPoint, Result<(), InjectError>) {
    let at = to_desktop(region, Rotation::None, s.x, s.y);
    // For measuring pen quality: RUST_LOG=ib_host::pen_samples=trace
    tracing::trace!(
        target: "ib_host::pen_samples",
        t_us = s.t_us,
        x = at.x,
        y = at.y,
        p = s.pressure,
        tilt_x = s.tilt_x,
        tilt_y = s.tilt_y,
        buttons = ?s.buttons,
        state = ?s.state,
        "sample"
    );
    (at, sink.emit(&s, at))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ib_inject::{FakePenSink, InjectError, PointerSink};
    use ib_protocol::{PenState, TouchPhase};
    use std::cell::Cell;
    use std::sync::{Arc, Mutex};

    /// Shares the fake's recordings with the test after the thread exits.
    struct Shared(Arc<Mutex<FakePenSink>>);

    impl PenSink for Shared {
        fn name(&self) -> &'static str {
            "shared-fake"
        }

        fn features(&self) -> ib_protocol::PenFeatures {
            self.0.lock().unwrap().features()
        }

        fn emit(
            &mut self,
            s: &PenSample,
            at: ib_geometry::DesktopPoint,
        ) -> Result<(), InjectError> {
            self.0.lock().unwrap().emit(s, at)
        }

        fn release(&mut self) -> Result<(), InjectError> {
            self.0.lock().unwrap().release()
        }

        fn pointer(&mut self) -> Option<&mut dyn PointerSink> {
            Some(self)
        }
    }

    impl PointerSink for Shared {
        fn scroll(&mut self, dx: f64, dy: f64) -> Result<(), InjectError> {
            self.0.lock().unwrap().scroll(dx, dy)
        }

        fn scroll_end(&mut self) -> Result<(), InjectError> {
            self.0.lock().unwrap().scroll_end()
        }

        fn move_pointer(&mut self, at: ib_geometry::DesktopPoint) -> Result<(), InjectError> {
            self.0.lock().unwrap().move_pointer(at)
        }

        fn touch(&mut self, frame: &[TouchPoint]) -> Result<(), InjectError> {
            self.0.lock().unwrap().touch(frame)
        }
    }

    /// What a simulated run injected, with the host time (µs) of each scroll
    /// and touch frame.
    struct Simulated {
        fake: FakePenSink,
        scroll_at: Vec<u64>,
        touch_at: Vec<u64>,
    }

    /// Runs [`event_loop`] on a simulated clock: each input arrives at its
    /// host time (µs), and waiting for a deadline jumps the clock there. The
    /// script should end with [`PenInput::Shutdown`].
    fn simulate(script: Vec<(u64, PenInput)>) -> Simulated {
        let fake = Arc::new(Mutex::new(FakePenSink::default()));
        let region = Region {
            x: 0,
            y: 0,
            width: 1001,
            height: 1001,
        };
        let mut t = PenThread::new(Box::new(Shared(fake.clone())), region, Problems::default());
        let clock = Cell::new(0u64);
        let mut script = script.into_iter().peekable();
        let (mut scroll_at, mut touch_at) = (Vec::new(), Vec::new());
        event_loop(
            &mut t,
            || clock.get(),
            |deadline| {
                // Stamp what the previous iteration injected.
                {
                    let f = fake.lock().unwrap();
                    scroll_at.resize(f.scrolls.len(), clock.get());
                    touch_at.resize(f.touch_frames.len(), clock.get());
                }
                let next_at = script.peek().map(|&(at, _)| at);
                match (next_at, deadline) {
                    (Some(at), d) if d.is_none_or(|d| at <= d) => {
                        clock.set(clock.get().max(at));
                        Ok(script.next().unwrap().1)
                    }
                    (_, Some(d)) => {
                        clock.set(clock.get().max(d));
                        Err(RecvTimeoutError::Timeout)
                    }
                    _ => Err(RecvTimeoutError::Disconnected),
                }
            },
        );
        drop(t);
        let fake = std::mem::take(&mut *fake.lock().unwrap());
        Simulated {
            fake,
            scroll_at,
            touch_at,
        }
    }

    /// A quick downward flick at the centre: 8 steps of 1% of the height,
    /// 8 ms apart; the fingers lift at 64 ms.
    fn flick() -> Vec<(u64, PenInput)> {
        (1..=8u64)
            .map(|i| (i * 8_000, scroll(0.01, i * 8_000, i == 8)))
            .collect()
    }

    /// A hover sample batch from the pen.
    fn hover(seq: u32, t_us: u64) -> PenInput {
        PenInput::Batch(PenBatch {
            seq,
            samples: vec![PenSample {
                t_us,
                x: 0.25,
                y: 0.25,
                state: PenState::Hover,
                ..Default::default()
            }],
        })
    }

    #[test]
    fn two_finger_scroll_targets_fingers_and_continues_with_inertia() {
        let mut script = vec![(0, PenInput::SetTouchMapping(TouchMapping::Absolute))];
        script.extend(flick());
        // Let inertia run for 400 ms after the lift.
        script.push((464_000, PenInput::Shutdown));
        let Simulated {
            fake, scroll_at, ..
        } = simulate(script);

        assert_eq!(
            fake.pointer_moves.len(),
            1,
            "pointer moves once, at gesture start"
        );
        assert!((fake.pointer_moves[0].x - 500.0).abs() < 1.0);
        let finger_total: f64 = fake.scrolls.iter().take(8).map(|s| s.1).sum();
        let total: f64 = fake.scrolls.iter().map(|s| s.1).sum();
        assert!(
            finger_total >= 80.0,
            "content follows the fingers (≥1:1), got {finger_total}"
        );
        assert!(
            total > finger_total * 1.2,
            "inertia continues after lift: {total} vs {finger_total}"
        );
        assert!(
            fake.scrolls.iter().all(|s| s.1 >= 0.0 && s.0 == 0.0),
            "direction preserved"
        );
        assert_eq!(
            fake.scroll_ends, 0,
            "still coasting: the gesture isn't over"
        );
        // Lift at 64 ms, shutdown at 464 ms: a tick every 8 ms in between.
        let ticks = &scroll_at[8..];
        assert_eq!(ticks.first(), Some(&72_000));
        assert_eq!(ticks.last(), Some(&456_000));
        assert!(ticks.windows(2).all(|w| w[1] - w[0] == FLING_TICK_US));
    }

    #[test]
    fn inertia_ticks_on_time_while_pen_batches_stream() {
        // The pen hovers at 500 Hz (faster than the inertia tick) during and
        // after the flick.
        let mut script = flick();
        script.extend((1..=200u32).map(|i| {
            let t = u64::from(i) * 2_000;
            (t, hover(i, t))
        }));
        script.sort_by_key(|&(at, _)| at);
        script.push((400_000, PenInput::Shutdown));
        let Simulated {
            fake, scroll_at, ..
        } = simulate(script);

        assert_eq!(fake.events.len(), 200, "every pen batch is injected");
        let ticks = &scroll_at[8..];
        assert!(
            ticks.len() >= 40,
            "inertia keeps ticking, got {} ticks",
            ticks.len()
        );
        assert_eq!(
            ticks[0],
            64_000 + FLING_TICK_US,
            "first tick 8 ms after lift"
        );
        assert!(
            ticks.windows(2).all(|w| w[1] - w[0] == FLING_TICK_US),
            "ticks every 8 ms: {ticks:?}"
        );
    }

    #[test]
    fn resting_fingers_are_kept_alive_while_pen_batches_stream() {
        let fingers = |phase| {
            PenInput::Touch(vec![
                TouchContact {
                    id: 0,
                    x: 0.4,
                    y: 0.5,
                    phase,
                },
                TouchContact {
                    id: 1,
                    x: 0.6,
                    y: 0.5,
                    phase,
                },
            ])
        };
        let mut script = vec![(0, fingers(TouchPhase::Down))];
        // Pen batches every 5 ms, well inside the 50 ms keep-alive interval.
        script.extend((1..=59u32).map(|i| {
            let t = u64::from(i) * 5_000;
            (t, hover(i, t))
        }));
        script.push((300_000, PenInput::Shutdown));
        let Simulated { fake, touch_at, .. } = simulate(script);

        assert_eq!(fake.events.len(), 59, "every pen batch is injected");
        assert_eq!(
            touch_at,
            vec![0, 50_000, 100_000, 150_000, 200_000, 250_000],
            "the fingers go down, then are re-sent every 50 ms"
        );
        assert!(
            fake.touch_frames[1..]
                .iter()
                .all(|f| f.len() == 2 && f.iter().all(|p| p.phase == TouchPhase::Move)),
            "keep-alives repeat the resting fingers"
        );
    }

    #[test]
    fn nothing_pending_means_no_deadline() {
        let fake = Arc::new(Mutex::new(FakePenSink::default()));
        let region = Region {
            x: 0,
            y: 0,
            width: 100,
            height: 100,
        };
        let t = PenThread::new(Box::new(Shared(fake)), region, Problems::default());
        assert_eq!(t.next_deadline_us(), None);
    }

    /// Runs `inputs` through a pen thread with a fake sink; returns the fake.
    fn run_inputs(inputs: Vec<PenInput>) -> FakePenSink {
        let fake = Arc::new(Mutex::new(FakePenSink::default()));
        let f2 = fake.clone();
        let region = Region {
            x: 0,
            y: 0,
            width: 1000,
            height: 1000,
        };
        let (tx, h) = spawn(
            Box::new(move || Ok(Box::new(Shared(f2)) as Box<dyn PenSink>)),
            region,
            Problems::default(),
        )
        .unwrap();
        for i in inputs {
            tx.send(i).unwrap();
        }
        tx.send(PenInput::Shutdown).unwrap();
        h.join().unwrap();
        std::mem::take(&mut *fake.lock().unwrap())
    }

    fn scroll(dy: f32, t_us: u64, end: bool) -> PenInput {
        PenInput::Scroll {
            x: 0.5,
            y: 0.5,
            dx: 0.0,
            dy,
            t_us,
            end,
        }
    }

    #[test]
    fn a_scroll_that_stops_before_lifting_ends_at_once() {
        let fake = run_inputs(vec![
            scroll(0.01, 8_000, false),
            scroll(0.01, 16_000, false),
            // Fingers rest 200 ms, then lift: no inertia.
            scroll(0.0, 216_000, true),
        ]);
        assert_eq!(
            fake.scrolls.len(),
            2,
            "the two movements scroll; the lift adds none"
        );
        assert_eq!(fake.scroll_ends, 1);
    }

    #[test]
    fn the_pen_ends_a_coasting_scroll() {
        let mut inputs: Vec<PenInput> = (1..=8u64)
            .map(|i| scroll(0.01, i * 8_000, i == 8))
            .collect();
        inputs.push(PenInput::Transition(PenSample {
            t_us: 100_000,
            x: 0.5,
            y: 0.5,
            pressure: 0.5,
            state: PenState::Contact,
            ..Default::default()
        }));
        let fake = run_inputs(inputs);
        assert_eq!(fake.scroll_ends, 1);
    }

    #[test]
    fn no_scroll_no_end() {
        let fake = run_inputs(vec![PenInput::Disconnected]);
        assert_eq!(fake.scroll_ends, 0);
    }

    /// A pen backend that can't be created is a problem in the host's
    /// status, with the backend's own reason.
    #[test]
    fn a_pen_backend_that_cant_start_is_reported() {
        let problems = Problems::default();
        let region = Region {
            x: 0,
            y: 0,
            width: 100,
            height: 100,
        };
        let (_tx, h) = spawn(
            Box::new(|| Err(InjectError::Unavailable("no /dev/uinput".into()))),
            region,
            problems.clone(),
        )
        .unwrap();
        h.join().unwrap();
        let status = problems.status().borrow().clone();
        assert_eq!(status.problems.len(), 1);
        assert_eq!(status.problems[0].kind, ProblemKind::PenInjection);
        assert!(status.problems[0].summary.contains("no /dev/uinput"));
    }

    /// Fails every pen sample with `error()` until `refuse` is cleared.
    struct Refusing {
        refuse: Arc<std::sync::atomic::AtomicBool>,
        error: fn() -> InjectError,
    }

    impl PenSink for Refusing {
        fn name(&self) -> &'static str {
            "refusing-fake"
        }

        fn features(&self) -> ib_protocol::PenFeatures {
            ib_protocol::PenFeatures::default()
        }

        fn emit(&mut self, _: &PenSample, _: ib_geometry::DesktopPoint) -> Result<(), InjectError> {
            if self.refuse.load(std::sync::atomic::Ordering::Relaxed) {
                Err((self.error)())
            } else {
                Ok(())
            }
        }

        fn release(&mut self) -> Result<(), InjectError> {
            Ok(())
        }
    }

    fn refusing(
        error: fn() -> InjectError,
    ) -> (PenThread, Problems, Arc<std::sync::atomic::AtomicBool>) {
        let problems = Problems::default();
        let refuse = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let sink = Refusing {
            refuse: refuse.clone(),
            error,
        };
        let region = Region {
            x: 0,
            y: 0,
            width: 100,
            height: 100,
        };
        (
            PenThread::new(Box::new(sink), region, problems.clone()),
            problems,
            refuse,
        )
    }

    /// The pen stops reaching the computer: reported, and cleared once a
    /// sample goes through again.
    #[test]
    fn a_pen_backend_that_stops_working_is_reported_until_it_works() {
        let (mut t, problems, refuse) =
            refusing(|| InjectError::Unavailable("the desktop ended remote control".into()));
        t.handle(hover(1, 1), 1);
        assert!(problems.has(ProblemKind::PenInjection));
        t.handle(hover(2, 2), 2);
        assert!(problems.has(ProblemKind::PenInjection));
        refuse.store(false, std::sync::atomic::Ordering::Relaxed);
        t.handle(hover(3, 3), 3);
        assert_eq!(problems.status().borrow().problems, []);
    }

    /// macOS asks for the Accessibility permission at the first pen event:
    /// that is the problem shown, not a broken backend.
    #[test]
    fn a_pen_not_allowed_to_post_input_asks_for_the_permission() {
        let (mut t, problems, _refuse) =
            refusing(|| InjectError::PermissionDenied("Accessibility".into()));
        t.handle(hover(1, 1), 1);
        let status = problems.status().borrow().clone();
        assert_eq!(status.problems.len(), 1);
        assert_eq!(status.problems[0].kind, ProblemKind::Accessibility);
    }

    /// An event the OS rejected now and then is no problem of the host's.
    #[test]
    fn a_rejected_event_is_not_a_problem() {
        let (mut t, problems, _refuse) = refusing(|| InjectError::Rejected("one event".into()));
        t.handle(hover(1, 1), 1);
        assert_eq!(problems.status().borrow().problems, []);
    }

    /// Takes every sample and does nothing with it, so timing measures the
    /// pen thread, not a sink.
    struct Discarding;

    impl PenSink for Discarding {
        fn name(&self) -> &'static str {
            "discarding-fake"
        }

        fn features(&self) -> ib_protocol::PenFeatures {
            ib_protocol::PenFeatures::default()
        }

        fn emit(&mut self, s: &PenSample, at: DesktopPoint) -> Result<(), InjectError> {
            std::hint::black_box((s, at));
            Ok(())
        }

        fn release(&mut self) -> Result<(), InjectError> {
            Ok(())
        }
    }

    /// The pen thread's own time per pen batch (one sample, as a tablet
    /// sends at its pen rate), without the channel and the sink. Timing,
    /// so not run by default:
    /// `cargo test -p ib-host --release --lib pen_thread::tests::time_per_pen_batch -- --ignored --nocapture`
    #[test]
    #[ignore = "timing: run in release and read the output"]
    fn time_per_pen_batch() {
        const BATCHES: u32 = 1_000_000;
        let region = Region {
            x: 0,
            y: 0,
            width: 2560,
            height: 1600,
        };
        let mut t = PenThread::new(Box::new(Discarding), region, Problems::default());
        let inputs: Vec<PenInput> = (1..=BATCHES)
            .map(|i| {
                let t_us = u64::from(i) * 2_000;
                PenInput::Batch(PenBatch {
                    seq: i,
                    samples: vec![PenSample {
                        t_us,
                        x: 0.5,
                        y: 0.5,
                        pressure: 0.5,
                        state: PenState::Contact,
                        ..Default::default()
                    }],
                })
            })
            .collect();
        let started = std::time::Instant::now();
        for input in inputs {
            t.handle(input, 0);
            std::hint::black_box(t.next_deadline_us());
        }
        let per_batch = started.elapsed() / BATCHES;
        println!("pen thread: {per_batch:?} per batch");
        assert!(per_batch < std::time::Duration::from_micros(50));
    }

    #[test]
    fn maps_and_injects_then_releases_on_disconnect() {
        let fake = Arc::new(Mutex::new(FakePenSink::default()));
        let f2 = fake.clone();
        let region = Region {
            x: 100,
            y: 0,
            width: 1001,
            height: 501,
        };
        let (tx, h) = spawn(
            Box::new(move || Ok(Box::new(Shared(f2)) as Box<dyn PenSink>)),
            region,
            Problems::default(),
        )
        .unwrap();

        let s = |t_us, x, y| PenSample {
            t_us,
            x,
            y,
            pressure: 0.5,
            state: PenState::Contact,
            ..Default::default()
        };
        tx.send(PenInput::Batch(PenBatch {
            seq: 1,
            samples: vec![s(1, 0.0, 0.0), s(2, 1.0, 1.0)],
        }))
        .unwrap();
        tx.send(PenInput::Disconnected).unwrap();
        tx.send(PenInput::Shutdown).unwrap();
        h.join().unwrap();

        let fake = fake.lock().unwrap();
        let pts: Vec<(f64, f64)> = fake.events.iter().map(|(_, p)| (p.x, p.y)).collect();
        assert_eq!(pts, vec![(100.0, 0.0), (1100.0, 500.0)]);
        assert!(fake.releases >= 1);
    }
}

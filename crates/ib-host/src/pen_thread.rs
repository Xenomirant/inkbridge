//! Dedicated pen-injection thread.
//!
//! Owns the [`PenSink`] and, for each tablet's session, a [`Source`]: its
//! [`PenStream`] reassembler, its region and display, its finger gestures
//! and its scrolling. Inputs arrive over a channel from the async network
//! tasks, tagged with their session. Each sample is mapped to desktop
//! coordinates and injected immediately.
//!
//! The computer has one pen, so one session holds it at a time and only its
//! input reaches the sink (ADR-0014, decisions 4 and 5):
//! - a hovering pen takes only a free pen (no session holds it);
//! - a pen touching its screen takes the pen from a holder that is only
//!   hovering or out of range, never in the middle of a stroke;
//! - fingers (touch and scrolling) are dropped while the holder's stroke
//!   runs, and otherwise take the pen like a touching pen;
//! - keys and text always go through.
//!
//! Hand-over takes the old holder's pen out of range (`release`), moves the
//! sink to the new holder's display if it differs, and then injects the new
//! sample. What a display is (the extra screen, its own input) reaches the
//! sink when a session says it shows it, so hand-over looks nothing up.
//!
//! A session that asked ([`Input::WatchPen`]) is told when the pen moves to
//! another tablet and when it comes back or is free (ADR-0014, decision
//! 11), after the sample that moved it was injected. Only at hand-over:
//! the holder's own samples cost nothing more.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread::JoinHandle;
use std::time::Duration;

use ib_geometry::{DesktopPoint, Region, Rotation, to_desktop};
use ib_inject::{DisplayRoute, InjectError, PenSink, TouchPoint};
use ib_protocol::{PenBatch, PenSample, PenState, TouchContact, TouchPhase};
use ib_session::PenStream;

use crate::problems::{ProblemKind, Problems};
use crate::scroll::ScrollEngine;
use crate::touch::{TouchMapper, TouchMapping};

/// How often resting fingers are re-sent so the OS keeps them down (µs).
const TOUCH_KEEPALIVE_US: u64 = 50_000;

/// Inertia tick interval (~120 Hz, µs): smooth regardless of the network.
const FLING_TICK_US: u64 = 8_000;

/// A tablet's session, as the pen thread tells them apart. The host gives
/// each session its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SessionId(pub u64);

impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug)]
pub enum PenInput {
    /// Input from one session's tablet, or how that session maps it.
    Session(SessionId, Input),
    Shutdown,
}

/// What a session sends to the pen thread.
#[derive(Debug)]
pub enum Input {
    Batch(PenBatch),
    Transition(PenSample),
    SetRegion(Region),
    /// The tablet now shows another display (the capture backend's id),
    /// and how input reaches it. The sink learns the route at once, so
    /// moving the pen there later is quick.
    SetDisplay(u64, Region, DisplayRoute),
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
    /// Tell the session, through `PenWatch`, whether the pen is on another
    /// tablet: at once if it is, then whenever that changes.
    WatchPen(PenWatch),
    /// The tablet disconnected: release the pen if it held it, and forget
    /// the session.
    Disconnected,
}

/// Hears whether the pen is on another tablet (`true`) or not. Runs on the
/// pen thread at hand-over, so it must not block.
pub struct PenWatch(pub Box<dyn FnMut(bool) + Send>);

impl std::fmt::Debug for PenWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PenWatch")
    }
}

pub type SinkFactory = Box<dyn FnOnce() -> Result<Box<dyn PenSink>, InjectError> + Send>;

/// Starts the pen thread. The sink is created **on** the thread, so
/// backends with thread affinity are safe; `display` is the display (id
/// and bounds, as listed) it is made on, if known. A backend that can't be
/// used (or isn't allowed to post input) is raised in `problems`.
pub fn spawn(
    make_sink: SinkFactory,
    region: Region,
    display: Option<(u64, Region)>,
    problems: Problems,
) -> std::io::Result<(Sender<PenInput>, JoinHandle<()>)> {
    let (tx, rx) = channel();
    let handle = std::thread::Builder::new()
        .name("inkbridge-pen".into())
        .spawn(move || {
            crate::platform::raise_thread_priority();
            match make_sink() {
                Ok(sink) => run(sink, region, display, &rx, problems),
                Err(e) => {
                    tracing::error!("pen injection unavailable: {e}");
                    problems.pen_failed(&e);
                }
            }
        })?;
    Ok((tx, handle))
}

fn run(
    sink: Box<dyn PenSink>,
    region: Region,
    display: Option<(u64, Region)>,
    rx: &Receiver<PenInput>,
    problems: Problems,
) {
    tracing::info!(backend = sink.name(), ?region, "pen thread ready");
    let mut t = PenThread::new(sink, region, problems);
    t.sink_display = display;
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
            Ok(PenInput::Session(id, input)) => t.handle(id, input, now_us()),
            Err(RecvTimeoutError::Timeout) => {}
        }
        t.run_due(now_us());
    }
}

/// State owned by the pen thread.
struct PenThread {
    sink: Box<dyn PenSink>,
    /// Where a session's pen maps until it says otherwise.
    region: Region,
    /// The session that holds the pen, with its state. Kept apart from
    /// `others`, so the holder's input needs no lookup.
    holder: Option<(SessionId, Source)>,
    /// The other sessions. None of them has a gesture running: a session
    /// that loses the pen ends its gestures.
    others: HashMap<SessionId, Source>,
    /// The display the sink was last put on.
    sink_display: Option<(u64, Region)>,
    /// Where the pen last was (pointer position).
    pointer: DesktopPoint,
    /// Where a pen backend that stops working is reported.
    problems: Problems,
    /// The last pen sample failed: one that goes through clears the
    /// problem. A flag, so samples that go through cost nothing more.
    failing: bool,
    /// The pen changed hands (or a session started watching it): the
    /// watching sessions are told once the input is handled.
    moved: bool,
}

/// One session's input state.
#[derive(Debug)]
struct Source {
    region: Region,
    /// The display the session shows, once it said.
    display: Option<(u64, Region)>,
    stream: PenStream,
    /// Its pen touches the screen in the last sample injected: a stroke
    /// runs. Only the holder's is ever set.
    contact: bool,
    touch: TouchMapper,
    mapping: TouchMapping,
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
    /// Told whether the pen is on another tablet, if the session asked.
    watch: Option<Watching>,
    /// How evenly the current gesture's frames arrive (for the debug log).
    touch_stats: Option<TouchStats>,
}

/// Arrival of one gesture's touch frames, logged when it ends: the network
/// can hold frames back and deliver them in a burst, which the computer
/// shows as a stutter.
#[derive(Debug, Clone, Copy)]
struct TouchStats {
    start_us: u64,
    last_us: u64,
    frames: u32,
    max_gap_us: u64,
    /// Gaps over 30 ms (two frames of a 60 Hz screen).
    long_gaps: u32,
}

impl TouchStats {
    const LONG_GAP_US: u64 = 30_000;

    fn new(now_us: u64) -> Self {
        Self {
            start_us: now_us,
            last_us: now_us,
            frames: 1,
            max_gap_us: 0,
            long_gaps: 0,
        }
    }

    fn frame(&mut self, now_us: u64) {
        let gap = now_us.saturating_sub(self.last_us);
        self.max_gap_us = self.max_gap_us.max(gap);
        if gap > Self::LONG_GAP_US {
            self.long_gaps += 1;
        }
        self.frames += 1;
        self.last_us = now_us;
    }

    fn log(&self) {
        tracing::debug!(
            frames = self.frames,
            ms = self.last_us.saturating_sub(self.start_us) / 1000,
            max_gap_ms = self.max_gap_us / 1000,
            long_gaps = self.long_gaps,
            "touch gesture"
        );
    }
}

/// A session's [`PenWatch`] and what it was last told (a session starts
/// with `false`).
#[derive(Debug)]
struct Watching {
    watch: PenWatch,
    told: bool,
}

impl Source {
    fn new(region: Region) -> Self {
        Self {
            region,
            display: None,
            stream: PenStream::new(),
            contact: false,
            // Pen-only sessions show no image on the tablet: anchor at the cursor.
            touch: TouchMapper::new(TouchMapping::AnchoredAtPointer),
            mapping: TouchMapping::AnchoredAtPointer,
            scroll: ScrollEngine::new(),
            scrolling: false,
            scroll_open: false,
            fling_due_us: 0,
            last_touch_us: 0,
            watch: None,
            touch_stats: None,
        }
    }

    /// Tells the session whether the pen is on another tablet, if it
    /// watches and that changed.
    fn tell(&mut self, elsewhere: bool) {
        if let Some(w) = &mut self.watch
            && w.told != elsewhere
        {
            w.told = elsewhere;
            (w.watch.0)(elsewhere);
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
    fn run_due(&mut self, sink: &mut dyn PenSink, now_us: u64) {
        if self.scroll.is_flinging() && now_us >= self.fling_due_us {
            let (dx, dy) = self.scroll.tick(now_us);
            self.inject_scroll(sink, dx, dy);
            self.finish_scroll_if_over(sink);
            self.fling_due_us = now_us.saturating_add(FLING_TICK_US);
        }
        if now_us >= self.last_touch_us.saturating_add(TOUCH_KEEPALIVE_US)
            && let Some(frame) = self.touch.keep_alive()
        {
            let frame = frame.to_vec();
            inject_touch(sink, &frame);
            self.last_touch_us = now_us;
        }
    }

    fn on_touch(
        &mut self,
        sink: &mut dyn PenSink,
        contacts: Vec<TouchContact>,
        pointer: DesktopPoint,
        now_us: u64,
    ) {
        let contacts: Vec<TouchContact> = contacts
            .into_iter()
            .filter(|c| c.x.is_finite() && c.y.is_finite())
            .map(|c| TouchContact {
                x: c.x.clamp(0.0, 1.0),
                y: c.y.clamp(0.0, 1.0),
                ..c
            })
            .collect();
        let frame = self.touch.map(&contacts, self.region, pointer);
        inject_touch(sink, &frame);
        self.last_touch_us = now_us;
        match &mut self.touch_stats {
            Some(stats) => stats.frame(now_us),
            None => self.touch_stats = Some(TouchStats::new(now_us)),
        }
        if self.touch.keep_alive().is_none()
            && let Some(stats) = self.touch_stats.take()
        {
            stats.log();
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the fields of Input::Scroll plus the sink and the host time"
    )]
    fn on_scroll(
        &mut self,
        sink: &mut dyn PenSink,
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
        t_us: u64,
        end: bool,
        now_us: u64,
    ) {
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
                if let Err(e) = sink.pointer().map_or(Ok(()), |p| p.move_pointer(at)) {
                    tracing::debug!("{e}");
                }
            }
        }
        let px = (
            f64::from(dx) * f64::from(self.region.width),
            f64::from(dy) * f64::from(self.region.height),
        );
        let (sx, sy) = self.scroll.on_move(px.0, px.1, t_us);
        self.inject_scroll(sink, sx, sy);
        if end {
            self.scrolling = false;
            self.scroll.on_end(t_us, now_us);
            self.fling_due_us = now_us.saturating_add(FLING_TICK_US);
            self.finish_scroll_if_over(sink);
        }
    }

    fn inject_scroll(&mut self, sink: &mut dyn PenSink, dx: f64, dy: f64) {
        if dx == 0.0 && dy == 0.0 {
            return;
        }
        match sink.pointer().map_or_else(
            || Err(InjectError::unsupported("scrolling")),
            |p| p.scroll(dx, dy),
        ) {
            Ok(()) => self.scroll_open = true,
            Err(e) => tracing::debug!("{e}"),
        }
    }

    /// Tells the sink the scroll gesture ended, once the fingers are up and
    /// inertia has stopped.
    fn finish_scroll_if_over(&mut self, sink: &mut dyn PenSink) {
        if self.scroll_open && !self.scrolling && !self.scroll.is_flinging() {
            self.scroll_open = false;
            if let Err(e) = sink
                .pointer()
                .map_or(Ok(()), ib_inject::PointerSink::scroll_end)
            {
                tracing::debug!("{e}");
            }
        }
    }

    /// Ends the session's finger gestures: fingers cancelled, scrolling and
    /// inertia stopped.
    fn cancel_gestures(&mut self, sink: &mut dyn PenSink) {
        let cancelled = self.touch.cancel();
        if !cancelled.is_empty() {
            inject_touch(sink, &cancelled);
        }
        self.scroll.stop();
        self.scrolling = false;
        self.finish_scroll_if_over(sink);
    }

    /// Ends whatever the session has going on the sink: its gestures, and
    /// its pen if it may be in range. Before it loses the pen or leaves.
    fn let_go(&mut self, sink: &mut dyn PenSink) {
        self.cancel_gestures(sink);
        self.contact = false;
        if self.stream.release().is_some()
            && let Err(e) = sink.release()
        {
            tracing::warn!("{e}");
        }
    }
}

impl PenThread {
    fn new(sink: Box<dyn PenSink>, region: Region, problems: Problems) -> Self {
        Self {
            sink,
            region,
            holder: None,
            others: HashMap::new(),
            sink_display: None,
            pointer: DesktopPoint {
                x: f64::from(region.x),
                y: f64::from(region.y),
            },
            problems,
            failing: false,
            moved: false,
        }
    }

    /// Whether session `id` holds the pen.
    fn holds(&self, id: SessionId) -> bool {
        self.holder.as_ref().is_some_and(|(h, _)| *h == id)
    }

    /// The state of session `id`, made on its first input.
    fn source(&mut self, id: SessionId) -> &mut Source {
        source_in(&mut self.holder, &mut self.others, self.region, id)
    }

    /// Handles one input of session `id` at host time `now_us`, then tells
    /// the watching sessions if the pen changed hands.
    fn handle(&mut self, id: SessionId, input: Input, now_us: u64) {
        self.handle_input(id, input, now_us);
        if self.moved {
            self.moved = false;
            self.tell_where_the_pen_is();
        }
    }

    /// Tells each watching session whether another session holds the pen.
    ///
    /// "Elsewhere" means another session holds the pen, also after its pen
    /// lifted or left range, not only while its stroke runs (ADR-0014
    /// decision 11).
    fn tell_where_the_pen_is(&mut self) {
        let held = self.holder.is_some();
        if let Some((_, src)) = &mut self.holder {
            src.tell(false);
        }
        for src in self.others.values_mut() {
            src.tell(held);
        }
    }

    fn handle_input(&mut self, id: SessionId, input: Input, now_us: u64) {
        match input {
            Input::Batch(batch) => {
                for s in self.source(id).stream.on_batch(batch) {
                    self.pen(id, s);
                }
            }
            Input::Transition(t) => {
                if let Some(s) = self.source(id).stream.on_transition(t) {
                    self.pen(id, s);
                }
            }
            Input::SetRegion(r) => self.source(id).region = r,
            Input::SetDisplay(display, bounds, route) => {
                self.sink.describe_display(display, route);
                self.set_display(id, display, bounds);
            }
            Input::SetTouchMapping(m) => {
                let src = source_in(&mut self.holder, &mut self.others, self.region, id);
                src.cancel_gestures(&mut *self.sink);
                src.mapping = m;
                src.touch = TouchMapper::new(m);
            }
            Input::Touch(contacts) => {
                // A frame that only lifts fingers starts nothing.
                let starts = contacts
                    .iter()
                    .any(|c| matches!(c.phase, TouchPhase::Down | TouchPhase::Move));
                if self.may_gesture(id, starts) {
                    let pointer = self.pointer;
                    if let Some((_, src)) = &mut self.holder {
                        src.on_touch(&mut *self.sink, contacts, pointer, now_us);
                    }
                }
            }
            Input::Scroll {
                x,
                y,
                dx,
                dy,
                t_us,
                end,
            } => {
                if self.may_gesture(id, !end)
                    && let Some((_, src)) = &mut self.holder
                {
                    src.on_scroll(&mut *self.sink, x, y, dx, dy, t_us, end, now_us);
                }
            }
            Input::Text(text) => {
                // Content isn't logged; it is what the user types.
                tracing::debug!(chars = text.chars().count(), "typing text from the tablet");
                if let Err(e) = self.sink.keys().map_or_else(
                    || Err(InjectError::unsupported("typing")),
                    |k| k.type_text(&text),
                ) {
                    tracing::warn!("{e}");
                }
            }
            Input::Key(key, modifiers) => {
                tracing::debug!(?key, ?modifiers, "key from the tablet");
                if let Err(e) = self.sink.keys().map_or_else(
                    || Err(InjectError::unsupported("keys")),
                    |k| k.key(key, modifiers),
                ) {
                    tracing::warn!("{e}");
                }
            }
            Input::WatchPen(watch) => {
                self.source(id).watch = Some(Watching { watch, told: false });
                self.moved = true;
            }
            Input::Disconnected => {
                if self.holds(id) {
                    if let Some((_, mut src)) = self.holder.take() {
                        src.let_go(&mut *self.sink);
                    }
                    self.moved = true;
                    tracing::debug!(session = %id, "the pen is free");
                } else {
                    self.others.remove(&id);
                }
            }
        }
    }

    /// Session `id` now shows `display`: the sink follows at once if the
    /// session holds the pen or nobody does, and at hand-over otherwise.
    /// A session's first display, the one it starts on, leaves a sink that
    /// is there already alone: moving it there again would lift the pen
    /// for nothing. Later ones always put the sink there, as
    /// the display may have been made again under the same id.
    fn set_display(&mut self, id: SessionId, display: u64, bounds: Region) {
        let free = self.holder.is_none();
        let holds = self.holds(id);
        let source = self.source(id);
        let first = source.display.is_none();
        source.display = Some((display, bounds));
        if first && self.sink_display == Some((display, bounds)) {
            return;
        }
        if holds || free {
            // Nothing may stay pressed on the display we leave.
            if let Some((_, src)) = &mut self.holder {
                src.cancel_gestures(&mut *self.sink);
            }
            let _ = self.sink.release();
            self.sink.set_display(display, bounds);
            self.sink_display = Some((display, bounds));
        }
    }

    /// Whether finger input of session `id` goes through. It does for the
    /// holder, and takes a free pen. Another session's is dropped while the
    /// holder's stroke runs; otherwise, if it `starts` a gesture (more than
    /// lifting fingers), the session takes the pen.
    fn may_gesture(&mut self, id: SessionId, starts: bool) -> bool {
        match &self.holder {
            Some((h, _)) if *h == id => return true,
            Some((_, h)) if h.contact || !starts => return false,
            _ => {}
        }
        self.hand_over(id);
        true
    }

    /// Gives the pen to session `to`: the old holder's gestures end and its
    /// pen leaves proximity, and the sink moves to the new holder's display
    /// if that differs.
    fn hand_over(&mut self, to: SessionId) {
        let next = self
            .others
            .remove(&to)
            .unwrap_or_else(|| Source::new(self.region));
        if let Some((old, mut src)) = self.holder.take() {
            tracing::debug!(from = %old, %to, "the pen moves to another tablet");
            src.let_go(&mut *self.sink);
            self.others.insert(old, src);
        }
        if let Some((display, bounds)) = next.display
            && next.display != self.sink_display
        {
            self.sink.set_display(display, bounds);
            self.sink_display = next.display;
        }
        self.holder = Some((to, next));
        self.moved = true;
    }

    /// Host time (µs) the next periodic job is due, if any is pending. Only
    /// the holder can have gestures running.
    fn next_deadline_us(&self) -> Option<u64> {
        self.holder
            .as_ref()
            .and_then(|(_, src)| src.next_deadline_us())
    }

    /// Runs the periodic jobs due at host time `now_us`.
    fn run_due(&mut self, now_us: u64) {
        if let Some((_, src)) = &mut self.holder {
            src.run_due(&mut *self.sink, now_us);
        }
    }

    /// One sample of session `id`'s pen: injected if the session holds the
    /// pen or may take it.
    fn pen(&mut self, id: SessionId, s: PenSample) {
        if !self.holds(id) {
            let takes = match &self.holder {
                // Out of range: nothing to show.
                None => s.state != PenState::OutOfRange,
                Some((_, h)) => s.state == PenState::Contact && !h.contact,
            };
            if !takes {
                return;
            }
            self.hand_over(id);
        }
        let Some((_, src)) = &mut self.holder else {
            return;
        };
        let contact = s.state == PenState::Contact;
        if contact {
            src.scroll.stop(); // writing stops any inertia at once
            src.finish_scroll_if_over(&mut *self.sink);
        }
        src.contact = contact;
        let (at, result) = emit(&mut self.sink, s, src.region);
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
}

/// The state of session `id` among the holder and the others, made with
/// `region` on its first input. Takes the fields, so the sink stays free.
fn source_in<'a>(
    holder: &'a mut Option<(SessionId, Source)>,
    others: &'a mut HashMap<SessionId, Source>,
    region: Region,
    id: SessionId,
) -> &'a mut Source {
    match holder {
        Some((h, src)) if *h == id => src,
        _ => others.entry(id).or_insert_with(|| Source::new(region)),
    }
}

fn inject_touch(sink: &mut dyn PenSink, frame: &[TouchPoint]) {
    // For measuring gestures: RUST_LOG=ib_host::touch_frames=trace
    if tracing::enabled!(target: "ib_host::touch_frames", tracing::Level::TRACE) {
        for p in frame {
            tracing::trace!(
                target: "ib_host::touch_frames",
                id = p.id,
                x = p.at.x,
                y = p.at.y,
                phase = ?p.phase,
            );
        }
    }
    if let Err(e) = sink.pointer().map_or_else(
        || Err(InjectError::unsupported("touch")),
        |p| p.touch(frame),
    ) {
        tracing::debug!("{e}");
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

        fn set_display(&mut self, id: u64, bounds: Region) {
            self.0.lock().unwrap().set_display(id, bounds);
        }

        fn release(&mut self) -> Result<(), InjectError> {
            self.0.lock().unwrap().release()
        }

        fn pointer(&mut self) -> Option<&mut dyn PointerSink> {
            Some(self)
        }

        fn keys(&mut self) -> Option<&mut dyn ib_inject::KeySink> {
            Some(self)
        }
    }

    impl ib_inject::KeySink for Shared {
        fn type_text(&mut self, text: &str) -> Result<(), InjectError> {
            self.0.lock().unwrap().type_text(text)
        }

        fn key(
            &mut self,
            key: ib_protocol::Key,
            modifiers: ib_protocol::Modifiers,
        ) -> Result<(), InjectError> {
            self.0.lock().unwrap().key(key, modifiers)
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

    /// Two tablets' sessions.
    const A: SessionId = SessionId(1);
    const B: SessionId = SessionId(2);

    /// Input from tablet A.
    fn a(input: Input) -> PenInput {
        PenInput::Session(A, input)
    }

    /// Input from tablet B.
    fn b(input: Input) -> PenInput {
        PenInput::Session(B, input)
    }

    /// A quick downward flick at the centre: 8 steps of 1% of the height,
    /// 8 ms apart; the fingers lift at 64 ms.
    fn flick() -> Vec<(u64, PenInput)> {
        (1..=8u64)
            .map(|i| (i * 8_000, a(scroll(0.01, i * 8_000, i == 8))))
            .collect()
    }

    /// A batch of one pen sample at (`x`, 0.25).
    fn pen(seq: u32, t_us: u64, x: f32, state: PenState) -> Input {
        Input::Batch(PenBatch {
            seq,
            samples: vec![PenSample {
                t_us,
                x,
                y: 0.25,
                pressure: if state == PenState::Contact { 0.5 } else { 0.0 },
                state,
                ..Default::default()
            }],
        })
    }

    /// A hover sample batch from the pen.
    fn hover(seq: u32, t_us: u64) -> Input {
        pen(seq, t_us, 0.25, PenState::Hover)
    }

    #[test]
    fn two_finger_scroll_targets_fingers_and_continues_with_inertia() {
        let mut script = vec![(0, a(Input::SetTouchMapping(TouchMapping::Absolute)))];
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
            (t, a(hover(i, t)))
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
            a(Input::Touch(vec![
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
            ]))
        };
        let mut script = vec![(0, fingers(TouchPhase::Down))];
        // Pen batches every 5 ms, well inside the 50 ms keep-alive interval.
        script.extend((1..=59u32).map(|i| {
            let t = u64::from(i) * 5_000;
            (t, a(hover(i, t)))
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

    /// Runs tablet A's `inputs` through a pen thread with a fake sink;
    /// returns the fake.
    fn run_inputs(inputs: Vec<Input>) -> FakePenSink {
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
            None,
            Problems::default(),
        )
        .unwrap();
        for i in inputs {
            tx.send(a(i)).unwrap();
        }
        tx.send(PenInput::Shutdown).unwrap();
        h.join().unwrap();
        std::mem::take(&mut *fake.lock().unwrap())
    }

    fn scroll(dy: f32, t_us: u64, end: bool) -> Input {
        Input::Scroll {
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
        let mut inputs: Vec<Input> = (1..=8u64)
            .map(|i| scroll(0.01, i * 8_000, i == 8))
            .collect();
        inputs.push(Input::Transition(PenSample {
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
        let fake = run_inputs(vec![Input::Disconnected]);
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
            None,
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
        t.handle(A, hover(1, 1), 1);
        assert!(problems.has(ProblemKind::PenInjection));
        t.handle(A, hover(2, 2), 2);
        assert!(problems.has(ProblemKind::PenInjection));
        refuse.store(false, std::sync::atomic::Ordering::Relaxed);
        t.handle(A, hover(3, 3), 3);
        assert_eq!(problems.status().borrow().problems, []);
    }

    /// macOS asks for the Accessibility permission at the first pen event:
    /// that is the problem shown, not a broken backend.
    #[test]
    fn a_pen_not_allowed_to_post_input_asks_for_the_permission() {
        let (mut t, problems, _refuse) =
            refusing(|| InjectError::PermissionDenied("Accessibility".into()));
        t.handle(A, hover(1, 1), 1);
        let status = problems.status().borrow().clone();
        assert_eq!(status.problems.len(), 1);
        assert_eq!(status.problems[0].kind, ProblemKind::Accessibility);
    }

    /// An event the OS rejected now and then is no problem of the host's.
    #[test]
    fn a_rejected_event_is_not_a_problem() {
        let (mut t, problems, _refuse) = refusing(|| InjectError::Rejected("one event".into()));
        t.handle(A, hover(1, 1), 1);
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
        let inputs: Vec<Input> = (1..=BATCHES)
            .map(|i| {
                let t_us = u64::from(i) * 2_000;
                Input::Batch(PenBatch {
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
            t.handle(A, input, 0);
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
            None,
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
        tx.send(a(Input::Batch(PenBatch {
            seq: 1,
            samples: vec![s(1, 0.0, 0.0), s(2, 1.0, 1.0)],
        })))
        .unwrap();
        tx.send(a(Input::Disconnected)).unwrap();
        tx.send(PenInput::Shutdown).unwrap();
        h.join().unwrap();

        let fake = fake.lock().unwrap();
        let pts: Vec<(f64, f64)> = fake.events.iter().map(|(_, p)| (p.x, p.y)).collect();
        assert_eq!(pts, vec![(100.0, 0.0), (1100.0, 500.0)]);
        assert!(fake.releases >= 1);
    }

    /// The x (in the simulated 1001-pixel region) of each injected pen
    /// sample: tablet A draws at 250, tablet B at 750.
    fn xs(fake: &FakePenSink) -> Vec<u32> {
        fake.events
            .iter()
            .map(|(_, at)| {
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "positions in a small test region"
                )]
                let x = at.x.round() as u32;
                x
            })
            .collect()
    }

    /// Each tablet stamps samples with its own clock, here three hours
    /// apart: one tablet's samples must not look stale to the other's.
    #[test]
    fn two_tablets_with_clocks_hours_apart_both_draw() {
        const LATER: u64 = 3 * 3_600_000_000;
        let script = vec![
            (1_000, a(pen(1, LATER + 1_000, 0.25, PenState::Contact))),
            (2_000, a(pen(2, LATER + 2_000, 0.25, PenState::Contact))),
            (3_000, a(pen(3, LATER + 3_000, 0.25, PenState::OutOfRange))),
            (4_000, b(pen(1, 1_000, 0.75, PenState::Contact))),
            (5_000, b(pen(2, 2_000, 0.75, PenState::Contact))),
            (6_000, b(pen(3, 3_000, 0.75, PenState::OutOfRange))),
            (7_000, a(pen(4, LATER + 7_000, 0.25, PenState::Contact))),
            (8_000, PenInput::Shutdown),
        ];
        let Simulated { fake, .. } = simulate(script);
        assert_eq!(
            xs(&fake),
            [250, 250, 250, 750, 750, 750, 250],
            "every sample of both tablets is drawn"
        );
        assert_eq!(fake.releases, 0, "each pen had left before the other came");
    }

    /// A pen touching its screen takes the pen from a tablet whose pen only
    /// hovers; a hovering pen takes only a free pen.
    #[test]
    fn contact_takes_the_pen_from_a_hovering_tablet() {
        let script = vec![
            (1_000, a(pen(1, 1_000, 0.25, PenState::Hover))),
            (2_000, b(pen(1, 2_000, 0.75, PenState::Hover))),
            (3_000, b(pen(2, 3_000, 0.75, PenState::Contact))),
            (4_000, a(pen(2, 4_000, 0.25, PenState::Hover))),
            (5_000, b(pen(3, 5_000, 0.75, PenState::OutOfRange))),
            (6_000, a(pen(3, 6_000, 0.25, PenState::Hover))),
            (7_000, a(pen(4, 7_000, 0.25, PenState::Contact))),
            (8_000, PenInput::Shutdown),
        ];
        let Simulated { fake, .. } = simulate(script);
        assert_eq!(
            xs(&fake),
            [250, 750, 750, 250],
            "A's hover takes the free pen, B's contact takes it from A, A's \
             hover doesn't take it back even with B's pen away, A's contact does"
        );
        assert_eq!(
            fake.releases, 1,
            "A's hovering pen leaves proximity at the hand-over; B's had left"
        );
    }

    #[test]
    fn a_stroke_is_never_preempted() {
        let script = vec![
            (1_000, a(pen(1, 1_000, 0.25, PenState::Contact))),
            (2_000, b(pen(1, 2_000, 0.75, PenState::Contact))),
            (3_000, b(pen(2, 3_000, 0.75, PenState::Hover))),
            (4_000, a(pen(2, 4_000, 0.25, PenState::Contact))),
            (5_000, b(pen(3, 5_000, 0.75, PenState::Contact))),
            (6_000, a(pen(3, 6_000, 0.25, PenState::Hover))),
            (7_000, b(pen(4, 7_000, 0.75, PenState::Contact))),
            (8_000, PenInput::Shutdown),
        ];
        let Simulated { fake, .. } = simulate(script);
        assert_eq!(
            xs(&fake),
            [250, 250, 250, 750],
            "B draws only once A's pen has lifted"
        );
        assert_eq!(fake.releases, 1);
    }

    #[test]
    fn disconnecting_another_tablet_leaves_the_stroke() {
        let script = vec![
            (1_000, a(pen(1, 1_000, 0.25, PenState::Contact))),
            (2_000, b(pen(1, 2_000, 0.75, PenState::Hover))),
            (3_000, b(Input::Disconnected)),
            (4_000, a(pen(2, 4_000, 0.25, PenState::Contact))),
            (5_000, PenInput::Shutdown),
        ];
        let Simulated { fake, .. } = simulate(script);
        assert_eq!(xs(&fake), [250, 250]);
        assert_eq!(fake.releases, 0, "A's pen stays down");
    }

    /// The tablet holding the pen leaves: its pen is released, and the pen
    /// is free for any other tablet, even one that only hovers.
    #[test]
    fn disconnecting_the_holder_frees_the_pen() {
        let script = vec![
            (1_000, a(pen(1, 1_000, 0.25, PenState::Contact))),
            (2_000, b(pen(1, 2_000, 0.75, PenState::Hover))),
            (3_000, a(Input::Disconnected)),
            (4_000, b(pen(2, 4_000, 0.75, PenState::Hover))),
            (5_000, PenInput::Shutdown),
        ];
        let Simulated { fake, .. } = simulate(script);
        assert_eq!(xs(&fake), [250, 750]);
        assert_eq!(fake.releases, 1, "A's pen is lifted once, when A leaves");
    }

    /// What the watching sessions were told, in order: (session, the pen
    /// is on another tablet).
    type Told = Arc<Mutex<Vec<(SessionId, bool)>>>;

    /// Session `id` watches the pen, recording into `told`.
    fn watch(id: SessionId, told: &Told) -> PenInput {
        let told = Arc::clone(told);
        PenInput::Session(
            id,
            Input::WatchPen(PenWatch(Box::new(move |elsewhere| {
                told.lock().unwrap().push((id, elsewhere));
            }))),
        )
    }

    /// Each tablet hears when the pen goes to another tablet and when it
    /// comes back or is free, once per change, not with every sample.
    #[test]
    fn tablets_hear_when_the_pen_moves_to_another_tablet_and_back() {
        let told = Told::default();
        let script = vec![
            (0, watch(A, &told)),
            (0, watch(B, &told)),
            (1_000, a(pen(1, 1_000, 0.25, PenState::Hover))),
            (2_000, a(pen(2, 2_000, 0.25, PenState::Contact))),
            (3_000, a(pen(3, 3_000, 0.25, PenState::Hover))),
            (4_000, b(pen(1, 4_000, 0.75, PenState::Contact))),
            (5_000, b(pen(2, 5_000, 0.75, PenState::Contact))),
            (6_000, b(pen(3, 6_000, 0.75, PenState::OutOfRange))),
            (7_000, a(pen(4, 7_000, 0.25, PenState::Contact))),
            (8_000, a(Input::Disconnected)),
            (9_000, PenInput::Shutdown),
        ];
        let Simulated { fake, .. } = simulate(script);
        assert_eq!(xs(&fake), [250, 250, 250, 750, 750, 750, 250]);
        assert_eq!(
            *told.lock().unwrap(),
            [
                (B, true),  // A's hover takes the free pen
                (B, false), // B's contact takes it (the holder hears first)
                (A, true),
                (A, false), // A's contact takes it back
                (B, true),
                (B, false), // A leaves: the pen is free
            ]
        );
    }

    /// A tablet that starts watching while another holds the pen hears it at
    /// once. A tablet whose contact doesn't get the pen (the other stroke
    /// runs) hears nothing new.
    #[test]
    fn a_tablet_starting_while_another_holds_the_pen_hears_it_at_once() {
        let told = Told::default();
        let script = vec![
            (0, watch(A, &told)),
            (1_000, a(pen(1, 1_000, 0.25, PenState::Contact))),
            (2_000, watch(B, &told)),
            (3_000, b(pen(1, 3_000, 0.75, PenState::Contact))),
            (4_000, b(Input::Disconnected)),
            (5_000, PenInput::Shutdown),
        ];
        simulate(script);
        assert_eq!(
            *told.lock().unwrap(),
            [(B, true)],
            "A holding the pen hears nothing, nor does B when it leaves"
        );
    }

    /// Only sessions that asked are told, and a third tablet hears nothing
    /// while the pen goes between the other two.
    #[test]
    fn only_watching_tablets_hear_and_only_when_it_changes_for_them() {
        const C: SessionId = SessionId(3);
        let told = Told::default();
        let script = vec![
            (0, watch(C, &told)),
            (1_000, a(pen(1, 1_000, 0.25, PenState::Contact))),
            (2_000, a(pen(2, 2_000, 0.25, PenState::Hover))),
            (3_000, b(pen(1, 3_000, 0.75, PenState::Contact))),
            (4_000, b(pen(2, 4_000, 0.75, PenState::Hover))),
            (5_000, a(pen(3, 5_000, 0.25, PenState::Contact))),
            (6_000, PenInput::Shutdown),
        ];
        simulate(script);
        assert_eq!(*told.lock().unwrap(), [(C, true)]);
    }

    /// The sample that takes the pen is injected before anyone is told.
    #[test]
    fn the_taking_sample_goes_first() {
        let fake = Arc::new(Mutex::new(FakePenSink::default()));
        let region = Region {
            x: 0,
            y: 0,
            width: 100,
            height: 100,
        };
        let mut t = PenThread::new(Box::new(Shared(fake.clone())), region, Problems::default());
        let injected_when_told = Arc::new(Mutex::new(Vec::new()));
        let (f, seen) = (fake.clone(), injected_when_told.clone());
        let watch = PenWatch(Box::new(move |_| {
            seen.lock().unwrap().push(f.lock().unwrap().events.len());
        }));
        t.handle(A, Input::WatchPen(watch), 0);
        t.handle(B, pen(1, 1_000, 0.5, PenState::Contact), 0);
        assert_eq!(*injected_when_told.lock().unwrap(), [1]);
    }

    /// Fingers on the other tablet wait for the stroke to end, then take the
    /// pen. Keys go through at any time.
    #[test]
    fn touch_and_scroll_from_another_tablet_wait_for_the_stroke() {
        let finger = |phase| {
            b(Input::Touch(vec![TouchContact {
                id: 0,
                x: 0.5,
                y: 0.5,
                phase,
            }]))
        };
        let script = vec![
            (1_000, a(pen(1, 1_000, 0.25, PenState::Contact))),
            (2_000, finger(TouchPhase::Down)),
            (3_000, b(scroll(0.01, 3_000, false))),
            (4_000, b(scroll(0.01, 4_000, true))),
            (5_000, finger(TouchPhase::Up)),
            (
                6_000,
                b(Input::Key(
                    ib_protocol::Key::Meta,
                    ib_protocol::Modifiers::NONE,
                )),
            ),
            (7_000, b(Input::Text("hi".into()))),
            (8_000, a(pen(2, 8_000, 0.25, PenState::Contact))),
            (9_000, a(pen(3, 9_000, 0.25, PenState::Hover))),
            (10_000, finger(TouchPhase::Down)),
            (11_000, finger(TouchPhase::Up)),
            (12_000, PenInput::Shutdown),
        ];
        let Simulated { fake, .. } = simulate(script);
        assert_eq!(xs(&fake), [250, 250, 250], "A's stroke and lift");
        assert_eq!(fake.keys.len(), 1, "keys go through mid-stroke");
        assert_eq!(fake.typed, ["hi"], "text goes through mid-stroke");
        assert!(fake.scrolls.is_empty(), "B's scroll is dropped mid-stroke");
        assert_eq!(
            fake.touch_frames.len(),
            2,
            "B's fingers count only after A's stroke: {:?}",
            fake.touch_frames
        );
        assert_eq!(fake.touch_frames[0][0].phase, TouchPhase::Down);
        assert_eq!(
            fake.releases, 1,
            "B's fingers take the pen from A's hovering pen"
        );
    }

    /// Records the order of what the pen thread asks of the sink.
    struct Logging(Arc<Mutex<Vec<String>>>);

    impl PenSink for Logging {
        fn name(&self) -> &'static str {
            "logging-fake"
        }

        fn features(&self) -> ib_protocol::PenFeatures {
            ib_protocol::PenFeatures::default()
        }

        fn emit(&mut self, s: &PenSample, _: DesktopPoint) -> Result<(), InjectError> {
            self.0.lock().unwrap().push(format!("{:?}", s.state));
            Ok(())
        }

        fn set_display(&mut self, id: u64, _: Region) {
            self.0.lock().unwrap().push(format!("display {id}"));
        }

        fn describe_display(&mut self, id: u64, _: DisplayRoute) {
            self.0.lock().unwrap().push(format!("describe {id}"));
        }

        fn release(&mut self) -> Result<(), InjectError> {
            self.0.lock().unwrap().push("release".into());
            Ok(())
        }
    }

    /// The pen follows the display of the tablet that holds it. Another
    /// tablet's display is used once that tablet takes the pen: its old
    /// holder's pen leaves first, and then the new sample is drawn. The
    /// sink learns what a display is when a session says it shows it,
    /// never at hand-over.
    #[test]
    fn the_pen_moves_to_the_display_of_the_tablet_taking_it() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let region = Region {
            x: 0,
            y: 0,
            width: 100,
            height: 100,
        };
        let mut t = PenThread::new(Box::new(Logging(log.clone())), region, Problems::default());
        let take = || std::mem::take(&mut *log.lock().unwrap());

        t.handle(A, Input::SetDisplay(1, region, DisplayRoute::default()), 0);
        assert_eq!(
            take(),
            ["describe 1", "release", "display 1"],
            "a free pen follows at once"
        );
        t.handle(A, hover(1, 1), 0);
        assert_eq!(take(), ["Hover"]);
        t.handle(B, Input::SetDisplay(2, region, DisplayRoute::default()), 0);
        assert_eq!(
            take(),
            ["describe 2"],
            "A holds the pen: it stays on A's display"
        );
        t.handle(B, hover(1, 2), 0);
        assert!(take().is_empty(), "a hovering pen doesn't take a held pen");
        t.handle(B, pen(2, 3, 0.5, PenState::Contact), 0);
        assert_eq!(take(), ["release", "display 2", "Contact"]);
        t.handle(B, Input::SetDisplay(3, region, DisplayRoute::default()), 0);
        assert_eq!(
            take(),
            ["describe 3", "release", "display 3"],
            "the holder moves the pen"
        );
        t.handle(B, pen(3, 4, 0.5, PenState::OutOfRange), 0);
        t.handle(A, pen(2, 5, 0.5, PenState::Contact), 0);
        assert_eq!(
            take(),
            ["OutOfRange", "display 1", "Contact"],
            "B's pen had left: nothing to release"
        );
        t.handle(B, Input::SetDisplay(1, region, DisplayRoute::default()), 0);
        t.handle(A, pen(3, 6, 0.5, PenState::OutOfRange), 0);
        t.handle(B, pen(4, 7, 0.5, PenState::Contact), 0);
        assert_eq!(
            take(),
            ["describe 1", "OutOfRange", "Contact"],
            "the same display: the pen stays"
        );
    }

    /// Each session says which display it starts on. The sink already
    /// there is left alone; a session starting elsewhere moves a free pen,
    /// and a display a session sets again (made again under the same id)
    /// moves it too.
    #[test]
    fn a_session_starting_where_the_pen_is_leaves_the_sink_alone() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let region = Region {
            x: 0,
            y: 0,
            width: 100,
            height: 100,
        };
        let mut t = PenThread::new(Box::new(Logging(log.clone())), region, Problems::default());
        t.sink_display = Some((1, region));
        let take = || std::mem::take(&mut *log.lock().unwrap());

        t.handle(A, Input::SetDisplay(1, region, DisplayRoute::default()), 0);
        assert_eq!(take(), ["describe 1"], "the sink is on A's display already");
        t.handle(A, Input::SetDisplay(1, region, DisplayRoute::default()), 0);
        assert_eq!(
            take(),
            ["describe 1", "release", "display 1"],
            "set again: made again"
        );
        t.handle(A, Input::Disconnected, 0);
        t.handle(B, Input::SetDisplay(2, region, DisplayRoute::default()), 0);
        assert_eq!(
            take(),
            ["describe 2", "release", "display 2"],
            "B starts elsewhere"
        );
    }

    /// Counts the times the desktop was asked to map the devices.
    struct CountingMapper(Arc<std::sync::atomic::AtomicUsize>);

    impl crate::linux_sink::Mapper for CountingMapper {
        fn extra_screen_shown(&mut self, _: &std::collections::BTreeSet<usize>) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Linux with uinput: two tablets taking turns, one on the main display
    /// and one on the extra screen. The extra screen's devices are made and
    /// mapped once, when its session shows it. Hand-over then only switches
    /// devices: no mapping (process spawns) and no display model lookup, and
    /// every sample lands on the devices of its tablet's display.
    #[test]
    fn hand_over_between_main_and_extra_screen_maps_nothing() {
        use crate::linux_sink::{DisplaySink, Uinput};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let main = Arc::new(Mutex::new(FakePenSink::default()));
        let extra = Arc::new(Mutex::new(FakePenSink::default()));
        let (mapped, made) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let sink = DisplaySink::new(
            Box::new(Shared(main.clone())),
            Some(Uinput {
                make_extra: Box::new({
                    let (extra, made) = (extra.clone(), made.clone());
                    move |_| {
                        made.fetch_add(1, Ordering::SeqCst);
                        Ok(Box::new(Shared(extra.clone())) as Box<dyn PenSink>)
                    }
                }),
                mapper: Box::new(CountingMapper(mapped.clone())),
            }),
        );
        let region = Region {
            x: 0,
            y: 0,
            width: 100,
            height: 100,
        };
        let mut t = PenThread::new(Box::new(sink), region, Problems::default());
        t.handle(A, Input::SetDisplay(1, region, DisplayRoute::default()), 0);
        t.handle(A, hover(1, 1), 0);
        let extra_screen = DisplayRoute {
            extra_screen: Some(0),
            ..DisplayRoute::default()
        };
        t.handle(B, Input::SetDisplay(7, region, extra_screen), 0);
        assert_eq!(made.load(Ordering::SeqCst), 1, "made when B shows it");
        assert_eq!(mapped.load(Ordering::SeqCst), 1, "mapped when B shows it");

        let mut seq = 1;
        for round in 0..3u64 {
            seq += 2;
            let at = 10 + round * 10;
            t.handle(B, pen(seq, at, 0.5, PenState::Contact), 0);
            t.handle(B, pen(seq + 1, at + 1, 0.5, PenState::OutOfRange), 0);
            t.handle(A, pen(seq, at + 2, 0.5, PenState::Contact), 0);
            t.handle(A, pen(seq + 1, at + 3, 0.5, PenState::OutOfRange), 0);
        }
        assert_eq!(made.load(Ordering::SeqCst), 1);
        assert_eq!(mapped.load(Ordering::SeqCst), 1, "hand-over maps nothing");
        let states = |fake: &Arc<Mutex<FakePenSink>>| -> Vec<PenState> {
            let f = fake.lock().unwrap();
            f.events.iter().map(|(s, _)| s.state).collect()
        };
        assert_eq!(
            states(&extra),
            [PenState::Contact, PenState::OutOfRange].repeat(3)
        );
        let mut on_main = vec![PenState::Hover];
        on_main.extend([PenState::Contact, PenState::OutOfRange].repeat(3));
        assert_eq!(states(&main), on_main);
        assert_eq!(extra.lock().unwrap().displays, [7, 7, 7]);
    }
}

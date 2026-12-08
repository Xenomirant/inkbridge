//! One capture shared by several consumers (a fan-out).
//!
//! The Wayland portal gives the host one stream of the main display. Every
//! tablet session that shows the main display reads it through a
//! [`SharedCapture`] made by one [`SharedSource`]:
//! - the source is opened when the first consumer needs it and dropped
//!   with the last consumer;
//! - it captures the smallest rectangle that holds every consumer's
//!   region, so a consumer alone gets exactly its region;
//! - the newest frame is kept behind an [`Arc`]. There is no queue: a
//!   consumer that reads slowly gets the newest frame when it asks and
//!   misses the ones in between;
//! - each consumer cuts its own region out of the frame, on its own
//!   thread, at its own pace;
//! - no thread of its own: whichever consumer waits for a frame while
//!   nobody else does reads the source and hands the frame to the others.
//!   A frame passes no extra thread, and a consumer that is busy
//!   elsewhere holds up no one.
//!
//! A consumer alone takes the frame as it is, without a copy, so it costs
//! what the source alone costs. With two or more, each gets a copy of its
//! region (CPU frames only), and one that starts on a still screen gets
//! the newest frame at once. One that joins a consumer alone waits for the
//! next change (the pen moving the cursor is one).

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use ib_protocol::Region;

use crate::{CaptureError, Display, Frame, FrameData, ScreenSource};

/// Opens the capture source the consumers share.
type Open = dyn Fn() -> Result<Box<dyn ScreenSource>, CaptureError> + Send + Sync;

/// Hands out consumers of one capture source. Cheap to clone: clones hand
/// out consumers of the same source.
#[derive(Clone)]
pub struct SharedSource {
    hub: Arc<Hub>,
}

impl std::fmt::Debug for SharedSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedSource")
            .field("name", &self.hub.name)
            .finish_non_exhaustive()
    }
}

struct Hub {
    name: &'static str,
    open: Box<Open>,
    state: Mutex<State>,
    /// A new frame, or the source is free again.
    changed: Condvar,
}

/// The source, as the consumers see it.
enum Inner {
    Closed,
    /// Open, and nobody works on it.
    Idle(Box<dyn ScreenSource>),
    /// A consumer works on it outside the lock (reads, opens or retargets
    /// it).
    Busy,
}

struct State {
    /// Each consumer's region, by id (`None` until it starts).
    consumers: HashMap<u64, Option<Region>>,
    next_id: u64,
    inner: Inner,
    /// The region the source captures, if it was started.
    applied: Option<Region>,
    /// The newest frame.
    latest: Option<Arc<Shot>>,
    /// The number of the newest frame; never goes back.
    seq: u64,
}

/// A frame of the shared source and the region it shows.
struct Shot {
    seq: u64,
    region: Region,
    capture_t_us: u64,
    width: u32,
    height: u32,
    data: Held,
}

/// A frame's contents, readable from several threads: CPU pixels by all
/// at once, GPU handles (which are only `Send`) one at a time, to clone
/// them.
enum Held {
    Cpu(Vec<u8>),
    Gpu(Mutex<FrameData>),
}

impl Shot {
    fn new(seq: u64, region: Region, frame: Frame) -> Self {
        Self {
            seq,
            region,
            capture_t_us: frame.capture_t_us,
            width: frame.width,
            height: frame.height,
            data: match frame.data {
                FrameData::Cpu(px) => Held::Cpu(px),
                gpu @ FrameData::Gpu(_) => Held::Gpu(Mutex::new(gpu)),
            },
        }
    }

    /// The frame, without a copy.
    fn into_frame(self) -> Frame {
        Frame {
            capture_t_us: self.capture_t_us,
            width: self.width,
            height: self.height,
            data: match self.data {
                Held::Cpu(px) => FrameData::Cpu(px),
                Held::Gpu(data) => data.into_inner().unwrap_or_else(PoisonError::into_inner),
            },
        }
    }

    /// A copy of the frame.
    fn to_frame(&self) -> Frame {
        Frame {
            capture_t_us: self.capture_t_us,
            width: self.width,
            height: self.height,
            data: match &self.data {
                Held::Cpu(px) => FrameData::Cpu(px.clone()),
                Held::Gpu(data) => data.lock().unwrap_or_else(PoisonError::into_inner).clone(),
            },
        }
    }
}

impl SharedSource {
    /// Shares the source that `open` makes. `open` runs when the first
    /// consumer starts, and again after the last one has gone and a new
    /// one starts. [`ScreenSource::displays`] of a consumer asks a source
    /// of its own from `open`, so that no consumer waits for another's
    /// read: `open` should be cheap, or the displays rarely asked.
    pub fn new(
        name: &'static str,
        open: impl Fn() -> Result<Box<dyn ScreenSource>, CaptureError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            hub: Arc::new(Hub {
                name,
                open: Box::new(open),
                state: Mutex::new(State {
                    consumers: HashMap::new(),
                    next_id: 0,
                    inner: Inner::Closed,
                    applied: None,
                    latest: None,
                    seq: 0,
                }),
                changed: Condvar::new(),
            }),
        }
    }

    /// A new consumer. It captures nothing until it starts.
    pub fn consumer(&self) -> SharedCapture {
        let mut s = self.hub.lock();
        s.next_id += 1;
        let id = s.next_id;
        s.consumers.insert(id, None);
        SharedCapture {
            hub: Arc::clone(&self.hub),
            id,
            region: None,
            seen: 0,
        }
    }

    /// Whether the shared source is open.
    pub fn is_open(&self) -> bool {
        !matches!(self.hub.lock().inner, Inner::Closed)
    }

    /// How many consumers there are.
    pub fn consumers(&self) -> usize {
        self.hub.lock().consumers.len()
    }
}

impl Hub {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Works on the source outside the lock, which `s` holds and the
    /// source must not be [`Inner::Busy`] in: opens it if it is closed,
    /// points it at the consumers' region if that changed, then waits up to
    /// `pull` for a frame (none: doesn't read). A frame becomes the newest
    /// one. Then the source is free again, or dropped if the last consumer
    /// went meanwhile.
    fn work(
        &self,
        mut s: MutexGuard<'_, State>,
        pull: Option<Duration>,
    ) -> Result<(), CaptureError> {
        let taken = std::mem::replace(&mut s.inner, Inner::Busy);
        let want = union(s.consumers.values().flatten().copied());
        let applied = s.applied;
        drop(s);
        let (mut source, mut applied) = match taken {
            Inner::Idle(source) => (source, applied),
            Inner::Closed | Inner::Busy => match (self.open)() {
                Ok(source) => (source, None),
                Err(e) => {
                    let mut s = self.lock();
                    s.inner = Inner::Closed;
                    s.applied = None;
                    drop(s);
                    self.changed.notify_all();
                    return Err(e);
                }
            },
        };
        let mut result = Ok(None);
        if let Some(want) = want
            && applied != Some(want)
        {
            match source.start(want) {
                Ok(()) => applied = Some(want),
                Err(e) => result = Err(e),
            }
        }
        if result.is_ok()
            && applied.is_some()
            && let Some(timeout) = pull
        {
            result = source.next_frame(timeout);
        }
        let mut s = self.lock();
        s.applied = applied;
        let result = match result {
            Ok(Some(frame)) => {
                if let Some(region) = applied {
                    s.seq += 1;
                    s.latest = Some(Arc::new(Shot::new(s.seq, region, frame)));
                }
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(e) => Err(e),
        };
        let closed = if s.consumers.is_empty() {
            s.inner = Inner::Closed;
            s.applied = None;
            s.latest = None;
            Some(source)
        } else {
            s.inner = Inner::Idle(source);
            None
        };
        drop(s);
        self.changed.notify_all();
        drop(closed);
        result
    }
}

/// One consumer of a [`SharedSource`]: a [`ScreenSource`] of its own
/// region. The shared source closes when the last one is dropped.
pub struct SharedCapture {
    hub: Arc<Hub>,
    id: u64,
    region: Option<Region>,
    /// The number of the last frame it gave (or skipped).
    seen: u64,
}

impl std::fmt::Debug for SharedCapture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedCapture")
            .field("name", &self.hub.name)
            .field("region", &self.region)
            .finish_non_exhaustive()
    }
}

impl ScreenSource for SharedCapture {
    fn name(&self) -> &'static str {
        self.hub.name
    }

    fn displays(&self) -> Result<Vec<Display>, CaptureError> {
        (self.hub.open)()?.displays()
    }

    /// Captures `region` from now on. Opens the shared source if it is
    /// closed. If another consumer is reading it, that one points it at
    /// the new region when its read ends.
    fn start(&mut self, region: Region) -> Result<(), CaptureError> {
        let mut s = self.hub.lock();
        s.consumers.insert(self.id, Some(region));
        self.region = Some(region);
        // The newest frame shows the screen as it is now: a consumer that
        // starts on a still screen gets it at once.
        self.seen = 0;
        if matches!(s.inner, Inner::Busy) {
            return Ok(());
        }
        self.hub.work(s, None)
    }

    fn next_frame(&mut self, timeout: Duration) -> Result<Option<Frame>, CaptureError> {
        let region = self
            .region
            .ok_or_else(|| CaptureError::Failed("capture not started".into()))?;
        let deadline = Instant::now() + timeout;
        let mut read = false;
        let mut s = self.hub.lock();
        loop {
            let newest = s
                .latest
                .as_ref()
                .filter(|shot| shot.seq > self.seen)
                .map(|shot| (shot.seq, shot.region));
            if let Some((seq, shown)) = newest {
                self.seen = seq;
                if covers(shown, region) {
                    // Alone: the frame as it is, without a copy.
                    if s.consumers.len() == 1 && shown == region {
                        let shot = s.latest.take().expect("just seen");
                        drop(s);
                        return Ok(Some(match Arc::try_unwrap(shot) {
                            Ok(shot) => shot.into_frame(),
                            Err(shot) => shot.to_frame(),
                        }));
                    }
                    let shot = Arc::clone(s.latest.as_ref().expect("just seen"));
                    drop(s);
                    if let Some(frame) = cut(&shot, region) {
                        return Ok(Some(frame));
                    }
                    s = self.hub.lock();
                }
                // Otherwise a frame from before the source was pointed at
                // this region: skipped.
                continue;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let busy = matches!(s.inner, Inner::Busy);
            if busy && !left.is_zero() {
                s = self
                    .hub
                    .changed
                    .wait_timeout(s, left)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            } else if !busy && (!read || !left.is_zero()) {
                read = true;
                self.hub.work(s, Some(left))?;
                s = self.hub.lock();
            } else {
                return Ok(None);
            }
        }
    }
}

impl Drop for SharedCapture {
    fn drop(&mut self) {
        let mut s = self.hub.lock();
        s.consumers.remove(&self.id);
        if !s.consumers.is_empty() {
            return;
        }
        // The last one: the source closes. A source being worked on is
        // closed by the one working on it, when it is done.
        s.latest = None;
        if matches!(s.inner, Inner::Busy) {
            return;
        }
        s.applied = None;
        let inner = std::mem::replace(&mut s.inner, Inner::Closed);
        drop(s);
        drop(inner);
    }
}

/// The smallest rectangle that holds every one of `regions`.
fn union(regions: impl Iterator<Item = Region>) -> Option<Region> {
    regions
        .map(|r| {
            let (x, y) = (i64::from(r.x), i64::from(r.y));
            (x, y, x + i64::from(r.width), y + i64::from(r.height))
        })
        .reduce(|a, b| (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3)))
        .map(|(x0, y0, x1, y1)| Region {
            x: i32::try_from(x0).unwrap_or(i32::MAX),
            y: i32::try_from(y0).unwrap_or(i32::MAX),
            width: u32::try_from(x1 - x0).unwrap_or(u32::MAX),
            height: u32::try_from(y1 - y0).unwrap_or(u32::MAX),
        })
}

/// Whether `outer` holds all of `inner`.
fn covers(outer: Region, inner: Region) -> bool {
    let (ox, oy, ix, iy) = (
        i64::from(outer.x),
        i64::from(outer.y),
        i64::from(inner.x),
        i64::from(inner.y),
    );
    ix >= ox
        && iy >= oy
        && ix + i64::from(inner.width) <= ox + i64::from(outer.width)
        && iy + i64::from(inner.height) <= oy + i64::from(outer.height)
}

/// `region` cut out of the shot, which `region` lies in. A frame of
/// another size than its region (a source that scales) is cut in
/// proportion. `None` for a GPU frame of a larger region, or an empty cut.
fn cut(shot: &Shot, region: Region) -> Option<Frame> {
    if region == shot.region {
        return Some(shot.to_frame());
    }
    let Held::Cpu(px) = &shot.data else {
        return None;
    };
    let outer = shot.region;
    let scale = |offset: i64, along: u32, frame_along: u32| -> u64 {
        u64::try_from(offset).unwrap_or(0) * u64::from(frame_along) / u64::from(along.max(1))
    };
    let x = scale(
        i64::from(region.x) - i64::from(outer.x),
        outer.width,
        shot.width,
    );
    let y = scale(
        i64::from(region.y) - i64::from(outer.y),
        outer.height,
        shot.height,
    );
    let w = scale(i64::from(region.width), outer.width, shot.width)
        .min(u64::from(shot.width).saturating_sub(x));
    let h = scale(i64::from(region.height), outer.height, shot.height)
        .min(u64::from(shot.height).saturating_sub(y));
    if w == 0 || h == 0 {
        return None;
    }
    let (x, y, w, h) = (x as usize, y as usize, w as usize, h as usize);
    let stride = shot.width as usize * 4;
    if px.len() < stride * shot.height as usize {
        return None;
    }
    let mut out = Vec::with_capacity(w * h * 4);
    for row in y..y + h {
        let start = row * stride + x * 4;
        out.extend_from_slice(&px[start..start + w * 4]);
    }
    Some(Frame {
        capture_t_us: shot.capture_t_us,
        width: w as u32,
        height: h as u32,
        data: FrameData::Cpu(out),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FakeScreenSource;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    /// What the pattern sources of one test did.
    #[derive(Default)]
    struct Log {
        opened: AtomicUsize,
        dropped: AtomicUsize,
        starts: Mutex<Vec<Region>>,
        /// Frames made so far (by every source of the test).
        frames: AtomicU64,
        /// Where the pixels of the last frame made are.
        last_pixels: AtomicUsize,
    }

    /// A 64x32 screen whose pixel at (x, y) is `[x, y, n, 255]` in frame
    /// `n`. It changes `changes` times, then stays still.
    struct Pattern {
        log: Arc<Log>,
        region: Option<Region>,
        changes: u64,
    }

    impl Drop for Pattern {
        fn drop(&mut self) {
            self.log.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl ScreenSource for Pattern {
        fn name(&self) -> &'static str {
            "pattern"
        }

        fn displays(&self) -> Result<Vec<Display>, CaptureError> {
            Ok(vec![Display {
                id: 0,
                name: "Pattern".into(),
                bounds: Region {
                    x: 0,
                    y: 0,
                    width: 64,
                    height: 32,
                },
                primary: true,
            }])
        }

        fn start(&mut self, region: Region) -> Result<(), CaptureError> {
            self.log.starts.lock().unwrap().push(region);
            self.region = Some(region);
            Ok(())
        }

        fn next_frame(&mut self, timeout: Duration) -> Result<Option<Frame>, CaptureError> {
            let r = self
                .region
                .ok_or_else(|| CaptureError::Failed("not started".into()))?;
            if self.log.frames.load(Ordering::SeqCst) >= self.changes {
                std::thread::sleep(timeout);
                return Ok(None);
            }
            let n = self.log.frames.fetch_add(1, Ordering::SeqCst) + 1;
            let mut px = Vec::with_capacity(r.width as usize * r.height as usize * 4);
            let (w, h) = (
                i32::try_from(r.width).unwrap(),
                i32::try_from(r.height).unwrap(),
            );
            for y in r.y..r.y + h {
                for x in r.x..r.x + w {
                    px.extend_from_slice(&[x as u8, y as u8, n as u8, 255]);
                }
            }
            self.log
                .last_pixels
                .store(px.as_ptr() as usize, Ordering::SeqCst);
            Ok(Some(Frame {
                capture_t_us: n,
                width: r.width,
                height: r.height,
                data: FrameData::Cpu(px),
            }))
        }
    }

    /// A shared pattern screen that changes `changes` times.
    fn pattern(changes: u64) -> (SharedSource, Arc<Log>) {
        let log = Arc::new(Log::default());
        let opens = Arc::clone(&log);
        let shared = SharedSource::new("pattern", move || {
            opens.opened.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(Pattern {
                log: Arc::clone(&opens),
                region: None,
                changes,
            }) as Box<dyn ScreenSource>)
        });
        (shared, log)
    }

    fn region(x: i32, y: i32, width: u32, height: u32) -> Region {
        Region {
            x,
            y,
            width,
            height,
        }
    }

    /// Pixel (x, y) of a CPU frame.
    fn pixel(frame: &Frame, x: u32, y: u32) -> [u8; 4] {
        let FrameData::Cpu(px) = &frame.data else {
            panic!("a CPU frame")
        };
        let i = (y * frame.width + x) as usize * 4;
        px[i..i + 4].try_into().unwrap()
    }

    fn next(capture: &mut SharedCapture) -> Frame {
        capture
            .next_frame(Duration::from_secs(5))
            .unwrap()
            .expect("a frame")
    }

    /// Two consumers of one source: it is opened once and captures the
    /// rectangle around both regions, and each gets its own region.
    #[test]
    fn two_consumers_get_their_own_region() {
        let (shared, log) = pattern(u64::MAX);
        let mut a = shared.consumer();
        let mut b = shared.consumer();
        a.start(region(0, 0, 8, 4)).unwrap();
        b.start(region(4, 2, 10, 6)).unwrap();
        assert_eq!(
            *log.starts.lock().unwrap(),
            [region(0, 0, 8, 4), region(0, 0, 14, 8)]
        );

        let fa = next(&mut a);
        let fb = next(&mut b);
        assert_eq!((fa.width, fa.height), (8, 4));
        assert_eq!((fb.width, fb.height), (10, 6));
        assert_eq!(pixel(&fa, 0, 0)[..2], [0, 0]);
        assert_eq!(pixel(&fa, 7, 3)[..2], [7, 3]);
        assert_eq!(pixel(&fb, 0, 0)[..2], [4, 2]);
        assert_eq!(pixel(&fb, 9, 5)[..2], [13, 7]);
        assert_eq!(log.opened.load(Ordering::SeqCst), 1);
    }

    /// A consumer alone gets the source's frames as they are: the source
    /// captures exactly its region, and the pixels are not copied.
    #[test]
    fn alone_a_frame_is_not_copied() {
        let (shared, log) = pattern(u64::MAX);
        let mut a = shared.consumer();
        a.start(region(2, 2, 6, 6)).unwrap();
        let frame = next(&mut a);
        let FrameData::Cpu(px) = &frame.data else {
            panic!("a CPU frame")
        };
        assert_eq!(px.as_ptr() as usize, log.last_pixels.load(Ordering::SeqCst));
        assert_eq!(*log.starts.lock().unwrap(), [region(2, 2, 6, 6)]);
    }

    /// A consumer that doesn't read holds up no one, and when it reads
    /// again it gets the newest frame, not the ones it missed.
    #[test]
    fn a_slow_consumer_gets_the_newest_frame() {
        let (shared, _log) = pattern(u64::MAX);
        let mut slow = shared.consumer();
        let mut fast = shared.consumer();
        slow.start(region(0, 0, 4, 4)).unwrap();
        fast.start(region(0, 0, 8, 8)).unwrap();
        assert_eq!(pixel(&next(&mut slow), 0, 0)[2], 1);
        for n in 1..=6 {
            assert_eq!(pixel(&next(&mut fast), 0, 0)[2], n);
        }
        assert_eq!(pixel(&next(&mut slow), 0, 0)[2], 6, "the newest frame");
        assert_eq!(pixel(&next(&mut slow), 0, 0)[2], 7, "then a new one");
    }

    /// A consumer waiting long for a still screen doesn't hold up another
    /// that waits less.
    #[test]
    fn a_long_wait_holds_up_no_one() {
        let (shared, _log) = pattern(0);
        let mut long = shared.consumer();
        let mut short = shared.consumer();
        long.start(region(0, 0, 4, 4)).unwrap();
        short.start(region(0, 0, 4, 4)).unwrap();
        let waiting = std::thread::spawn(move || {
            let got = long.next_frame(Duration::from_secs(1)).unwrap();
            (long, got)
        });
        std::thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        assert!(
            short
                .next_frame(Duration::from_millis(50))
                .unwrap()
                .is_none()
        );
        assert!(started.elapsed() < Duration::from_secs(1));
        let (_, got) = waiting.join().unwrap();
        assert!(got.is_none());
    }

    /// A consumer that starts on a still screen gets its picture at once,
    /// from the newest frame.
    #[test]
    fn a_new_consumer_gets_the_still_screen_at_once() {
        let (shared, log) = pattern(1);
        let mut a = shared.consumer();
        let mut b = shared.consumer();
        a.start(region(0, 0, 16, 16)).unwrap();
        b.start(region(0, 0, 16, 16)).unwrap();
        assert_eq!(pixel(&next(&mut a), 0, 0)[2], 1);
        let mut c = shared.consumer();
        c.start(region(2, 2, 4, 4)).unwrap();
        let frame = c.next_frame(Duration::ZERO).unwrap().expect("at once");
        assert_eq!(pixel(&frame, 0, 0), [2, 2, 1, 255]);
        assert_eq!(log.frames.load(Ordering::SeqCst), 1);
    }

    /// A consumer that moves to a region outside the captured one gets
    /// frames of its new region, also while another reads.
    #[test]
    fn a_consumer_moves() {
        let (shared, _log) = pattern(u64::MAX);
        let mut a = shared.consumer();
        let mut b = shared.consumer();
        a.start(region(0, 0, 4, 4)).unwrap();
        b.start(region(0, 0, 4, 4)).unwrap();
        next(&mut a);
        b.start(region(40, 20, 8, 8)).unwrap();
        let frame = next(&mut b);
        assert_eq!((frame.width, frame.height), (8, 8));
        assert_eq!(pixel(&frame, 0, 0)[..2], [40, 20]);
        let frame = next(&mut a);
        assert_eq!(pixel(&frame, 3, 3)[..2], [3, 3]);
    }

    /// The source closes with the last consumer, and opens again for the
    /// next one.
    #[test]
    fn the_source_closes_with_the_last_consumer() {
        let (shared, log) = pattern(u64::MAX);
        let mut a = shared.consumer();
        let mut b = shared.consumer();
        assert!(!shared.is_open(), "opened when used");
        a.start(region(0, 0, 4, 4)).unwrap();
        b.start(region(0, 0, 4, 4)).unwrap();
        next(&mut a);
        next(&mut b);
        drop(a);
        assert!(shared.is_open());
        drop(b);
        assert!(!shared.is_open());
        assert_eq!(log.dropped.load(Ordering::SeqCst), 1);
        assert_eq!(shared.consumers(), 0);

        let mut c = shared.consumer();
        c.start(region(0, 0, 4, 4)).unwrap();
        next(&mut c);
        assert_eq!(log.opened.load(Ordering::SeqCst), 2);
    }

    /// The displays come from the source, and asking for them neither
    /// opens the shared source nor waits for a consumer's read.
    #[test]
    fn displays_come_from_the_source() {
        let (shared, _log) = pattern(u64::MAX);
        let a = shared.consumer();
        let shown = a.displays().unwrap();
        assert_eq!(shown[0].bounds, region(0, 0, 64, 32));
        assert!(!shared.is_open());
    }

    /// Consumers on threads of their own, reading the fake screen at once,
    /// each get frames of their own region.
    #[test]
    fn consumers_on_two_threads_get_frames() {
        let shared = SharedSource::new("fake", || {
            Ok(Box::new(FakeScreenSource::default()) as Box<dyn ScreenSource>)
        });
        let readers: Vec<_> = [region(0, 0, 32, 16), region(16, 8, 48, 24)]
            .into_iter()
            .map(|r| {
                let mut capture = shared.consumer();
                std::thread::spawn(move || {
                    capture.start(r).unwrap();
                    for _ in 0..50 {
                        let frame = next(&mut capture);
                        assert_eq!((frame.width, frame.height), (r.width, r.height));
                    }
                })
            })
            .collect();
        for reader in readers {
            reader.join().unwrap();
        }
        assert!(!shared.is_open());
    }

    /// A source that can't start fails the consumer's start, and every
    /// read after it tries again.
    #[test]
    fn a_source_that_cannot_start_fails_the_consumer() {
        let tries = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&tries);
        let shared = SharedSource::new("broken", move || {
            counted.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(FakeScreenSource::unavailable("no display")) as Box<dyn ScreenSource>)
        });
        let mut a = shared.consumer();
        assert!(matches!(
            a.start(region(0, 0, 4, 4)),
            Err(CaptureError::Unavailable(_))
        ));
        assert!(a.start(region(0, 0, 4, 4)).is_err());
        assert!(a.next_frame(Duration::ZERO).is_err());
        assert_eq!(tries.load(Ordering::SeqCst), 1, "opened once");
    }

    #[test]
    fn regions_unite() {
        assert_eq!(union(std::iter::empty()), None);
        assert_eq!(
            union([region(-2, 4, 4, 4), region(1, 0, 2, 2)].into_iter()),
            Some(region(-2, 0, 5, 8))
        );
        assert!(covers(region(0, 0, 10, 10), region(2, 2, 8, 8)));
        assert!(!covers(region(0, 0, 10, 10), region(2, 2, 9, 8)));
    }

    /// A frame scaled by its source is cut in proportion.
    #[test]
    fn a_scaled_frame_is_cut_in_proportion() {
        let shot = Shot::new(
            1,
            region(0, 0, 8, 8),
            Frame {
                capture_t_us: 0,
                width: 4,
                height: 4,
                data: FrameData::Cpu((0..64).collect()),
            },
        );
        let frame = cut(&shot, region(4, 4, 4, 4)).unwrap();
        assert_eq!((frame.width, frame.height), (2, 2));
        assert_eq!(pixel(&frame, 0, 0)[0], (2 * 4 + 2) * 4);
    }

    /// A screen of one pixel that changes at every read.
    struct Tiny;

    impl ScreenSource for Tiny {
        fn name(&self) -> &'static str {
            "tiny"
        }

        fn displays(&self) -> Result<Vec<Display>, CaptureError> {
            Ok(Vec::new())
        }

        fn start(&mut self, _region: Region) -> Result<(), CaptureError> {
            Ok(())
        }

        fn next_frame(&mut self, _timeout: Duration) -> Result<Option<Frame>, CaptureError> {
            Ok(Some(Frame {
                capture_t_us: 0,
                width: 1,
                height: 1,
                data: FrameData::Cpu(vec![0; 4]),
            }))
        }
    }

    /// What sharing adds per frame: a consumer alone against the source
    /// read directly (bookkeeping only, no copy), and the copy that each
    /// of two consumers makes of a 2560x1440 frame. Timing, so not run by
    /// default:
    /// `cargo test -p ib-capture --release --lib shared::tests::time_per_shared_frame -- --ignored --nocapture`
    #[test]
    #[ignore = "timing: run in release and read the output"]
    fn time_per_shared_frame() {
        const FRAMES: u32 = 1_000_000;
        const COPIES: u32 = 100;
        let one = region(0, 0, 1, 1);
        let mut direct = Tiny;
        direct.start(one).unwrap();
        let started = Instant::now();
        for _ in 0..FRAMES {
            std::hint::black_box(direct.next_frame(Duration::ZERO).unwrap());
        }
        let direct_ns = started.elapsed() / FRAMES;

        let shared = SharedSource::new("tiny", || Ok(Box::new(Tiny) as Box<dyn ScreenSource>));
        let mut alone = shared.consumer();
        alone.start(one).unwrap();
        let started = Instant::now();
        for _ in 0..FRAMES {
            std::hint::black_box(alone.next_frame(Duration::ZERO).unwrap().unwrap());
        }
        let alone_ns = started.elapsed() / FRAMES;

        let screen = region(0, 0, 2560, 1440);
        let big = Shot::new(
            1,
            screen,
            Frame {
                capture_t_us: 0,
                width: screen.width,
                height: screen.height,
                data: FrameData::Cpu(vec![7; 2560 * 1440 * 4]),
            },
        );
        let started = Instant::now();
        for _ in 0..COPIES {
            std::hint::black_box(cut(&big, screen).unwrap());
        }
        let copy = started.elapsed() / COPIES;
        println!(
            "per frame: direct {direct_ns:?}, shared alone {alone_ns:?}; \
             the copy of a 2560x1440 frame for each of two consumers {copy:?}"
        );
    }
}

//! The computer's displays as the tablets see them: which one each tablet
//! shows, and tablets as extra screens. The logic is the same everywhere
//! (choosing, the two kinds of extra screen and their size steps, keeping
//! an extra screen a moment after a session for a reconnect); what differs
//! per OS sits behind [`DisplayBackend`]: listing the displays and making
//! virtual ones (`CGVirtualDisplay` on macOS, the Virtual Display Driver on
//! Windows, a GNOME virtual monitor on Linux).
//!
//! Each tablet, told apart by its fingerprint, has its own choice: the
//! display it shows, and whether it is an extra screen, of which kind and
//! size. A tablet starts on the display it showed last, also after the
//! host restarts ([`memory`]). If that display is gone, or another tablet
//! in session shows it, the tablet shows the main display.
//!
//! Each tablet that asks gets an extra screen of its own, up to as many as
//! the backend can make at once ([`DisplayBackend::max_screens`]) and the
//! host serves tablets ([`Displays::set_session_limit`]). Within that, one
//! tablet's extra screen is never taken by another. Only when every one is
//! in use does a tablet that asks take one: that of a tablet not in
//! session first, else that of the tablet whose pen was used longest ago
//! (ADR-0014 decision 2's order), and the tablet that had it shows the main
//! display.

mod memory;

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak};
use std::time::Duration;

use ib_capture::Display;
use ib_geometry::Region;

use memory::{Memory, Remembered, Shown};

/// Name of the tablet's own display in the display list.
pub const EXTRA_NAME: &str = "This tablet (extra screen)";

/// How long an extra display outlives its tablet's session, so a tablet
/// that reconnects finds its windows where they were.
const EXTRA_GRACE: Duration = Duration::from_secs(15);

/// A tablet, as the display model tells tablets apart.
pub type Owner = ib_transport::Fingerprint;

/// What an extra display is made for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExtraScreen {
    /// The tablet's drawing area in its pixels.
    pub viewport: (u32, u32),
    /// The part of it the display covers: all of it, or (`sharp`) as much
    /// as the tablet can show pixel for pixel.
    pub area: (u32, u32),
    /// The size of the picture the tablet is sent.
    pub picture: (u32, u32),
    /// Pixel for pixel on the tablet, with bars where the area is smaller
    /// than the drawing area; otherwise the picture is stretched to fill.
    pub sharp: bool,
    /// The size step, from larger text to more space (backends with
    /// [`DisplayBackend::size_steps`] > 1).
    pub step: usize,
}

/// Which of the host's extra screens a backend makes or reshapes, so it
/// can tell screens that exist at the same time apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot {
    /// Its place, below [`DisplayBackend::max_screens`]: for what the OS
    /// has a fixed number of (the driver's monitors on Windows). There is
    /// at most one screen at a place at a time: the model calls
    /// [`create`](DisplayBackend::create) for a place only once the screen
    /// made there last has been dropped, also when another thread drops
    /// it (a grace that ran out, a tablet choosing another display) or a
    /// request overtaken while the OS made it does. So the backend need
    /// not order a place's create and drop itself.
    pub index: usize,
    /// The tablet it is for, the same across sessions and host restarts:
    /// for what the OS keeps per screen (the arrangement macOS keeps by
    /// the display's serial, a portal restore token on Linux).
    pub owner: Owner,
}

/// The serial of `owner`'s extra screen of kind `sharp` on macOS. macOS
/// keeps a display's arrangement by its serial, so it is the same for a
/// tablet every time and differs between tablets and between kinds. It
/// comes from the fingerprint, a SHA-256, whose bytes are already evenly
/// spread: two tablets share one with a chance of 1 in 2^31. Never 0.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn mac_serial(owner: Owner, sharp: bool) -> u32 {
    let [a, b, c, d, ..] = owner.0;
    let even = (u32::from_be_bytes([a, b, c, d]) & !1).max(2);
    even | u32::from(sharp)
}

/// The name of the extra screen at place `index` on macOS, as System
/// Settings shows it: the second one is told apart by its number.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn mac_name(index: usize) -> String {
    match index {
        0 => "Inkbridge tablet".into(),
        i => format!("Inkbridge tablet {}", i + 1),
    }
}

/// A virtual display made for a tablet; it goes away when dropped.
pub trait VirtualScreen: Send {
    /// Its id in [`DisplayBackend::list`] (or the id it is listed under).
    /// Two screens that exist at once have different ids.
    fn id(&self) -> u64;

    /// Gives it a new shape or size, for `slot`: the same index it was
    /// made for, and the same tablet unless every extra screen was in use
    /// and another tablet takes this one. `Ok(false)` if it can't take
    /// that shape, or can't be the new tablet's (its serial is the old
    /// one's), and must be made again: the model drops it first.
    fn reshape(&mut self, wanted: &ExtraScreen, slot: Slot) -> anyhow::Result<bool>;

    /// The size to list it with, when the OS doesn't list it itself (the
    /// Linux virtual monitor is a stream of its own).
    fn own_listing(&self) -> Option<(u32, u32)> {
        None
    }

    /// Input that has to go through the virtual screen's own session
    /// (Linux), if any.
    fn input_sink(&self) -> Option<Box<dyn ib_inject::PenSink>> {
        None
    }

    /// Whether [`input_sink`](Self::input_sink) gives one. Asked once,
    /// when the screen is made, so a screen without input of its own is
    /// never locked for it (a reshape holds that lock while the OS works).
    fn has_input_sink(&self) -> bool {
        false
    }

    /// Capture that has to go through the virtual screen's own session
    /// (Linux), if any; otherwise the OS's capture of its id is used.
    fn capture(&self) -> Option<Box<dyn ib_capture::ScreenSource>> {
        None
    }
}

/// What differs per OS.
pub trait DisplayBackend: Send + Sync {
    /// The displays, main first.
    fn list(&self) -> Vec<Display>;

    /// Whether a display other than the main one can be shown.
    fn can_choose(&self) -> bool;

    /// Whether the tablet can become an extra screen here.
    fn virtual_supported(&self) -> bool;

    /// How many size steps an extra screen has (1: the OS's own scaling).
    fn size_steps(&self) -> usize {
        1
    }

    /// How many extra screens it can have at once, one per tablet. With
    /// one, a tablet that asks takes it from the tablet that has it. Asked
    /// with the model's lock held: it must not ask the OS.
    fn max_screens(&self) -> usize {
        1
    }

    /// Makes a virtual display for `slot`. Runs without the model's lock,
    /// and may wait for the user (GNOME asks first), also while another
    /// slot's screen is made, reshaped or dropped. Never while a screen is
    /// at `slot.index` ([`Slot::index`]).
    fn create(&self, wanted: &ExtraScreen, slot: Slot) -> anyhow::Result<Box<dyn VirtualScreen>>;
}

/// What a tablet shows and how it wants its extra screen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Choice {
    /// The display shown (its id), if not the main one.
    chosen: Option<u64>,
    /// It is an extra screen, or is made one again when it connects.
    extend: bool,
    /// The kind of extra screen: pixel for pixel, or filling the tablet.
    sharp: bool,
    /// The size step chosen on the tablet; `None`: the kind's default.
    step: Option<usize>,
}

impl Choice {
    fn recalled(r: Remembered) -> Self {
        Self {
            chosen: match r.shown {
                Shown::Display(id) => Some(id),
                Shown::Main | Shown::Extra => None,
            },
            extend: r.shown == Shown::Extra,
            sharp: r.sharp,
            step: r.step,
        }
    }

    /// The choice to keep. `on_extra`: the display chosen is an extra
    /// screen, whose id means nothing next time.
    fn remembered(self, on_extra: bool) -> Remembered {
        let shown = match self.chosen {
            _ if self.extend => Shown::Extra,
            Some(id) if !on_extra => Shown::Display(id),
            _ => Shown::Main,
        };
        Remembered {
            shown,
            sharp: self.sharp,
            step: self.step,
        }
    }
}

/// When a tablet's pen last touched its screen, `None` if not yet: read
/// by the display model only when an extra screen is taken, never on the
/// pen path. The session's [`InSession::pen_used_by`] gives it.
pub type LastPenUse = Arc<dyn Fn() -> Option<std::time::Instant> + Send + Sync>;

/// A [`LastPenUse`] kept per tablet.
#[derive(Clone)]
struct PenReader(LastPenUse);

impl std::fmt::Debug for PenReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("PenReader").field(&(self.0)()).finish()
    }
}

/// A tablet the display model knows.
#[derive(Debug, Default)]
struct Tablet {
    choice: Choice,
    /// When its pen was last used, as its newest session reads it.
    pen: Option<PenReader>,
    /// Its sessions running now.
    active: usize,
    /// Its sessions so far, so an old session's clean-up can't undo a
    /// newer one.
    sessions: u64,
}

/// A virtual screen, shared with an [`Displays::extend`] that reshapes it
/// without the state lock. Its lock may be held while taking the state
/// lock, never the other way round.
type Shared = Arc<Mutex<Placed>>;

fn lock(screen: &Shared) -> MutexGuard<'_, Placed> {
    screen
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The places ([`Slot::index`]) taken by a screen: being made, kept, or
/// still going from the OS. The model makes a screen at a place only once
/// the last one made there is gone, so a backend never has two at once at
/// one place. Its lock is taken last, after any other.
#[derive(Default)]
struct Places {
    taken: Mutex<HashSet<usize>>,
    freed: Condvar,
}

impl Places {
    fn taken(&self) -> MutexGuard<'_, HashSet<usize>> {
        self.taken
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether a screen is at `index`.
    fn is_taken(&self, index: usize) -> bool {
        self.taken().contains(&index)
    }

    /// Takes `index`, once the screen there is gone. Wait for it with no
    /// other lock held and no screen kept: the one waited for may be it.
    fn take(self: &Arc<Self>, index: usize) -> Lease {
        let mut taken = self.taken();
        while taken.contains(&index) {
            taken = self
                .freed
                .wait(taken)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        taken.insert(index);
        Lease {
            places: self.clone(),
            index,
        }
    }
}

/// A place taken in [`Places`]: it is free again when this is dropped.
struct Lease {
    places: Arc<Places>,
    index: usize,
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.places.taken().remove(&self.index);
        self.places.freed.notify_all();
    }
}

/// A virtual screen and its place, which it frees once gone from the OS.
struct Placed {
    /// Declared before `_lease`, so it is dropped first.
    screen: Box<dyn VirtualScreen>,
    /// Lives as long as the screen: see [`Displays::extra_alive`].
    alive: Arc<()>,
    _lease: Lease,
}

impl std::ops::Deref for Placed {
    type Target = Box<dyn VirtualScreen>;
    fn deref(&self) -> &Self::Target {
        &self.screen
    }
}

impl std::ops::DerefMut for Placed {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.screen
    }
}

/// An extra screen and the tablet it is.
struct Extra {
    screen: Shared,
    /// The screen's id, [`VirtualScreen::own_listing`] and
    /// [`VirtualScreen::has_input_sink`], kept here so that asking for them
    /// never waits for a reshape.
    id: u64,
    listing: Option<(u32, u32)>,
    own_input: bool,
    /// [`Placed::alive`], kept here so that asking for it never waits
    /// for a reshape.
    alive: Weak<()>,
    made_for: ExtraScreen,
    owner: Owner,
    /// Its [`Slot::index`].
    slot: usize,
    /// The request that made it, or gave it to `owner`: the lowest is held
    /// longest.
    since: u64,
}

/// A request for an extra screen while the OS works on it: the newest
/// for its slot.
#[derive(Clone, Copy, Debug)]
struct Claim {
    request: u64,
    owner: Owner,
}

/// A request's place: its slot and its number.
#[derive(Clone, Copy, Debug)]
struct Request {
    slot: usize,
    number: u64,
}

struct State {
    /// What a tablet starts with when the command line said (`--display`,
    /// `--extend`, `--sharp`).
    default: Choice,
    /// The command line chose the display (`--display`, `--extend`): it
    /// wins over what tablets showed last.
    default_set: bool,
    /// The command line chose the kind of extra screen (`--sharp`): it
    /// wins over the kind tablets had last, not over what they showed.
    sharp_set: bool,
    /// Counts the host's stops, so a session of an earlier run that ends
    /// late changes nothing.
    run: u64,
    /// Numbers the requests for extra screens.
    requests: u64,
    /// The newest request per slot while the OS makes or reshapes its
    /// screen: an older one for that slot gives up. A host stop clears it.
    claims: HashMap<usize, Claim>,
    /// The most tablets the host serves at once.
    session_limit: usize,
    tablets: HashMap<Owner, Tablet>,
    /// The extra screens, at most one per tablet.
    extras: Vec<Extra>,
    /// Extra screens removed that the OS may still list for a moment
    /// (macOS does): kept out of the menus until it no longer does, so a
    /// tablet can't choose a display that is going.
    going: Vec<u64>,
    memory: Memory,
}

impl State {
    /// The tablet `owner`, starting with what it showed last time.
    fn tablet(&mut self, owner: Owner) -> &mut Tablet {
        let Self {
            default,
            default_set,
            sharp_set,
            tablets,
            memory,
            ..
        } = self;
        tablets.entry(owner).or_insert_with(|| Tablet {
            choice: match memory.get(owner) {
                Some(r) if !*default_set => Choice {
                    sharp: if *sharp_set { default.sharp } else { r.sharp },
                    ..Choice::recalled(r)
                },
                _ => *default,
            },
            ..Tablet::default()
        })
    }

    fn choice(&mut self, owner: Owner) -> &mut Choice {
        &mut self.tablet(owner).choice
    }

    fn in_session(&self, owner: Owner) -> bool {
        self.tablets.get(&owner).is_some_and(|t| t.active > 0)
    }

    fn extra_of(&self, owner: Owner) -> Option<&Extra> {
        self.extras.iter().find(|e| e.owner == owner)
    }

    fn in_slot(&self, slot: usize) -> Option<&Extra> {
        self.extras.iter().find(|e| e.slot == slot)
    }

    fn is_extra(&self, id: u64) -> bool {
        self.extras.iter().any(|e| e.id == id)
    }

    /// Keeps what `owner` shows now for its next session.
    fn remember(&mut self, owner: Owner) {
        let choice = *self.choice(owner);
        let on_extra = choice.chosen.is_some_and(|id| self.is_extra(id));
        self.memory.set(owner, choice.remembered(on_extra));
    }

    /// The tablet holding `slot` (its newest request, else its screen's
    /// tablet), and since which request.
    fn holder(&self, slot: usize) -> Option<(Owner, u64)> {
        self.claims
            .get(&slot)
            .map(|c| (c.owner, c.request))
            .or_else(|| self.in_slot(slot).map(|e| (e.owner, e.since)))
    }

    /// The slot for `owner`'s request among the first `capacity`: the one
    /// of its screen or of its request in flight, else a free one (one
    /// whose last screen is gone from the OS first, see `going`), else the
    /// one to take from another tablet (returned too, see
    /// [`to_take`](Self::to_take)).
    fn pick(
        &self,
        owner: Owner,
        capacity: usize,
        going: impl Fn(usize) -> bool,
    ) -> (usize, Option<Owner>) {
        if let Some(e) = self.extra_of(owner) {
            return (e.slot, None);
        }
        if let Some((&slot, _)) = self.claims.iter().find(|(_, c)| c.owner == owner) {
            return (slot, None);
        }
        if let Some(free) = (0..capacity)
            .filter(|&s| self.holder(s).is_none())
            .min_by_key(|&s| going(s))
        {
            return (free, None);
        }
        self.to_take(capacity)
    }

    /// When every one of the first `capacity` slots is in use, the one a
    /// tablet that asks takes, and the tablet that has it: of a tablet not
    /// in session first, else of the tablet whose pen was used longest ago
    /// (a pen not used yet before any), as ADR-0014 decision 2 orders the
    /// sessions. Ties go to the screen held longest.
    fn to_take(&self, capacity: usize) -> (usize, Option<Owner>) {
        (0..capacity)
            .filter_map(|s| self.holder(s).map(|(o, since)| (s, o, since)))
            .min_by_key(|&(_, o, since)| {
                let in_session = self.in_session(o);
                let pen = if in_session { self.last_pen(o) } else { None };
                (in_session, pen, since)
            })
            .map_or((0, None), |(s, o, _)| (s, Some(o)))
    }

    /// When `owner`'s pen was last used, `None` if not yet or unknown.
    fn last_pen(&self, owner: Owner) -> Option<std::time::Instant> {
        self.tablets
            .get(&owner)
            .and_then(|t| t.pen.as_ref())
            .and_then(|p| (p.0)())
    }

    /// Removes the extra screen in `slot`; its tablet no longer shows it.
    /// Returns it, to be dropped after the state lock: removing it from
    /// the OS can take a while.
    #[must_use = "drop it after the state lock"]
    fn remove_slot(&mut self, slot: usize) -> Option<Extra> {
        let at = self.extras.iter().position(|e| e.slot == slot)?;
        let gone = self.extras.remove(at);
        self.going.push(gone.id);
        if let Some(t) = self.tablets.get_mut(&gone.owner)
            && t.choice.chosen == Some(gone.id)
        {
            t.choice.chosen = None;
        }
        Some(gone)
    }

    /// Removes `owner`'s extra screen, as [`remove_slot`](Self::remove_slot).
    #[must_use = "drop it after the state lock"]
    fn remove_owned(&mut self, owner: Owner) -> Option<Extra> {
        let slot = self.extra_of(owner)?.slot;
        self.remove_slot(slot)
    }

    /// `owner` takes the extra screen in `slot`: the tablet that had it, if
    /// another, shows the main display and is no longer an extra screen.
    fn hand_over(&mut self, slot: usize, owner: Owner) {
        let Some((from, id)) = self
            .in_slot(slot)
            .map(|e| (e.owner, e.id))
            .filter(|&(o, _)| o != owner)
        else {
            return;
        };
        let choice = self.choice(from);
        if choice.chosen == Some(id) {
            choice.chosen = None;
        }
        choice.extend = false;
        self.remember(from);
        tracing::info!(
            slot,
            "every extra screen is in use: one goes to the tablet that asked for it, the tablet \
             that had it shows the main display"
        );
    }

    /// Removes the extra screen in `slot` for a new one of `owner`'s,
    /// handing it over first. Returns it, to be dropped after the state
    /// lock.
    #[must_use = "drop it after the state lock"]
    fn clear_for(&mut self, slot: usize, owner: Owner) -> Option<Extra> {
        self.hand_over(slot, owner);
        self.remove_slot(slot)
    }

    /// Whether `request` is still the newest request for its slot.
    fn ensure_newest(&self, request: Request) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.claims
                .get(&request.slot)
                .is_some_and(|c| c.request == request.number),
            "a newer request for the extra screen came first"
        );
        Ok(())
    }
}

/// The displays and the extra screens of this host.
pub struct Displays {
    backend: Box<dyn DisplayBackend>,
    state: Mutex<State>,
    places: Arc<Places>,
    grace: Duration,
}

impl std::fmt::Debug for Displays {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Displays")
    }
}

static GLOBAL: OnceLock<Displays> = OnceLock::new();

/// Ends a request's claim on its slot when the request is over, unless a
/// newer one has it.
struct Done<'a> {
    displays: &'a Displays,
    request: Request,
}

impl Drop for Done<'_> {
    fn drop(&mut self) {
        let mut state = self.displays.state();
        let Request { slot, number } = self.request;
        if state.claims.get(&slot).is_some_and(|c| c.request == number) {
            state.claims.remove(&slot);
        }
    }
}

impl Displays {
    /// This computer's displays (one per process: the OS's displays are).
    pub fn get() -> &'static Self {
        GLOBAL.get_or_init(|| Self::new(platform_backend(), EXTRA_GRACE))
    }

    /// A display model over `backend` that serves one tablet at a time
    /// until [`set_session_limit`](Self::set_session_limit) says more.
    pub fn new(backend: Box<dyn DisplayBackend>, grace: Duration) -> Self {
        Self {
            backend,
            state: Mutex::new(State {
                default: Choice::default(),
                default_set: false,
                sharp_set: false,
                run: 0,
                requests: 0,
                claims: HashMap::new(),
                session_limit: 1,
                tablets: HashMap::new(),
                extras: Vec::new(),
                going: Vec::new(),
                memory: Memory::default(),
            }),
            places: Arc::default(),
            grace,
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The host serves up to `limit` tablets at once: up to that many
    /// extra screens, as many as the backend can make.
    pub fn set_session_limit(&self, limit: usize) {
        self.state().session_limit = limit.max(1);
    }

    /// How many extra screens there can be at once.
    fn capacity(&self, state: &State) -> usize {
        self.backend.max_screens().clamp(1, state.session_limit)
    }

    /// Keeps what each tablet shows in the file at `path` from now on (the
    /// config folder), and starts tablets on what it says they showed last.
    pub fn remember_in(&self, path: &Path) -> std::io::Result<()> {
        let memory = Memory::load(path)?;
        self.state().memory = memory;
        Ok(())
    }

    /// Stops writing to that file (the host stopped).
    pub fn stop_remembering(&self) {
        self.state().memory = Memory::default();
    }

    /// The displays the host could show, main display first; the extra
    /// screens under their own name.
    pub fn all(&self) -> Vec<Display> {
        self.listing(None)
    }

    /// The displays `owner` can choose from: the real ones and its own
    /// extra screen, not another tablet's.
    pub fn for_tablet(&self, owner: Owner) -> Vec<Display> {
        self.listing(Some(owner))
    }

    fn listing(&self, owner: Option<Owner>) -> Vec<Display> {
        let mut all = self.backend.list();
        let mut state = self.state();
        let State { extras, going, .. } = &mut *state;
        going.retain(|id| all.iter().any(|d| d.id == *id));
        all.retain(|d| !going.contains(&d.id) || extras.iter().any(|e| e.id == d.id));
        for extra in extras.iter() {
            let id = extra.id;
            let listed = owner.is_none_or(|o| o == extra.owner);
            match extra.listing {
                Some((width, height)) if listed => all.push(Display {
                    id,
                    name: EXTRA_NAME.into(),
                    // A stream of its own: its bounds start at 0,0.
                    bounds: Region {
                        x: 0,
                        y: 0,
                        width,
                        height,
                    },
                    primary: false,
                }),
                Some(_) => {}
                None if listed => {
                    for d in all.iter_mut().filter(|d| d.id == id) {
                        EXTRA_NAME.clone_into(&mut d.name);
                    }
                }
                None => all.retain(|d| d.id != id),
            }
        }
        all
    }

    /// Whether display `id` is connected (it may have been unplugged since
    /// it was chosen).
    pub fn connected(&self, id: u64) -> bool {
        self.all().iter().any(|d| d.id == id)
    }

    /// The display `owner` shows, if not the main one.
    pub fn chosen(&self, owner: Owner) -> Option<u64> {
        self.state().choice(owner).chosen
    }

    /// Position in [`for_tablet`](Self::for_tablet) of the display `owner`
    /// shows.
    pub fn current(&self, owner: Owner) -> usize {
        let chosen = self.chosen(owner);
        self.for_tablet(owner)
            .iter()
            .position(|d| Some(d.id) == chosen)
            .unwrap_or(0)
    }

    /// Makes the display at `index` of [`for_tablet`](Self::for_tablet)
    /// the one `owner` shows. The caller restarts its capture and tells
    /// the pen thread.
    pub fn switch(&self, owner: Owner, index: usize) -> anyhow::Result<Display> {
        let display = self.pick(&self.for_tablet(owner), index)?;
        let mut state = self.state();
        state.choice(owner).chosen = (!display.primary).then_some(display.id);
        state.remember(owner);
        Ok(display)
    }

    /// Makes display `id` the one `owner` shows, if it is still among
    /// those it can choose from (it was listed to the tablet before, and
    /// may have gone since). The caller restarts its capture and tells the
    /// pen thread.
    pub fn switch_to(&self, owner: Owner, id: u64) -> anyhow::Result<Display> {
        let index = self
            .for_tablet(owner)
            .iter()
            .position(|d| d.id == id)
            .ok_or_else(|| anyhow::anyhow!("that display is no longer there"))?;
        self.switch(owner, index)
    }

    /// Whether `owner` may go on showing `shown` (its id, `None`: the main
    /// display): it is still the display its choice says and still listed
    /// for it. Another tablet taking its extra screen, or the display going
    /// away, ends that.
    pub fn still_shows(&self, owner: Owner, shown: Option<u64>) -> bool {
        let chosen = self.chosen(owner);
        chosen == shown && chosen.is_none_or(|id| self.for_tablet(owner).iter().any(|d| d.id == id))
    }

    /// `--display`: tablets start on the display at `index` of
    /// [`all`](Self::all), whatever they showed last.
    pub fn set_default_display(&self, index: usize) -> anyhow::Result<Display> {
        let display = self.pick(&self.all(), index)?;
        let mut state = self.state();
        state.default.chosen = (!display.primary).then_some(display.id);
        state.default_set = true;
        Ok(display)
    }

    /// The display at `index` of `all`, if it can be shown.
    fn pick(&self, all: &[Display], index: usize) -> anyhow::Result<Display> {
        let Some(display) = all.get(index) else {
            anyhow::bail!(
                "there is no display {}. Connected displays:\n{}",
                index + 1,
                describe(all)
            );
        };
        if !display.primary {
            anyhow::ensure!(
                self.backend.can_choose() || self.is_extra(display.id),
                "choosing a display works on macOS and Windows only so far"
            );
        }
        Ok(display.clone())
    }

    /// One line per display for `--list-displays`.
    pub fn describe(&self) -> String {
        describe(&self.all())
    }

    /// Whether display `id` is one of the extra screens.
    pub fn is_extra(&self, id: u64) -> bool {
        self.state().is_extra(id)
    }

    pub fn extend_supported(&self) -> bool {
        self.backend.virtual_supported()
    }

    /// Whether `owner` is, or is made again, an extra screen.
    pub fn extend_wanted(&self, owner: Owner) -> bool {
        self.state().choice(owner).extend
    }

    /// The tablet's choice in its display menu.
    pub fn set_extend_wanted(&self, owner: Owner, wanted: bool) {
        let mut state = self.state();
        state.choice(owner).extend = wanted;
        state.remember(owner);
    }

    /// Whether `owner` could be an extra screen only by taking the screen
    /// of another tablet in session (every one is in use): one that
    /// connects doesn't take it away on its own. A request still with the
    /// OS doesn't count.
    pub fn extra_taken(&self, owner: Owner) -> bool {
        let state = self.state();
        let (slot, from) = state.pick(owner, self.capacity(&state), |_| false);
        from.is_some()
            && state
                .in_slot(slot)
                .is_some_and(|e| e.owner != owner && state.in_session(e.owner))
    }

    pub fn sharp_wanted(&self, owner: Owner) -> bool {
        self.state().choice(owner).sharp
    }

    pub fn set_sharp_wanted(&self, owner: Owner, wanted: bool) {
        let mut state = self.state();
        state.choice(owner).sharp = wanted;
        state.remember(owner);
    }

    /// `--extend`: tablets start as an extra screen, whatever they showed
    /// last.
    pub fn set_default_extend(&self, wanted: bool) {
        let mut state = self.state();
        state.default.extend = wanted;
        state.default_set = true;
    }

    /// `--sharp`: the extra screen is the pixel-for-pixel kind. Tablets
    /// still start on the display they showed last.
    pub fn set_default_sharp(&self, wanted: bool) {
        let mut state = self.state();
        state.default.sharp = wanted;
        state.sharp_set = true;
    }

    /// Whether the command line asked for an extra screen.
    pub fn extend_by_default(&self) -> bool {
        self.state().default.extend
    }

    pub fn size_steps(&self) -> usize {
        self.backend.size_steps().max(1)
    }

    /// The step a kind starts at: pixel for pixel for the sharp kind, a
    /// Mac's usual 1.5 for the one that fills the tablet.
    pub fn default_step(&self, sharp: bool) -> usize {
        if sharp || self.size_steps() < 3 { 0 } else { 2 }
    }

    /// The size step for `owner`'s extra display of kind `sharp`.
    pub fn step_wanted(&self, owner: Owner, sharp: bool) -> usize {
        let wanted = self.state().choice(owner).step;
        wanted.map_or_else(
            || self.default_step(sharp),
            |s| s.min(self.size_steps() - 1),
        )
    }

    /// The tablet chose a size step; `None` goes back to the kind's default.
    pub fn set_step_wanted(&self, owner: Owner, step: Option<usize>) {
        let mut state = self.state();
        state.choice(owner).step = step;
        state.remember(owner);
    }

    /// What `owner`'s extra display was made for, while it has one.
    pub fn extra_screen(&self, owner: Owner) -> Option<ExtraScreen> {
        self.state().extra_of(owner).map(|e| e.made_for)
    }

    /// Input that must go through extra screen `id`'s own session (Linux).
    /// Waits for no reshape unless the screen has such input (Linux, whose
    /// reshape only compares sizes).
    pub fn extra_input_sink(&self, id: u64) -> Option<Box<dyn ib_inject::PenSink>> {
        let screen = self
            .state()
            .extras
            .iter()
            .find(|e| e.id == id && e.own_input)
            .map(|e| e.screen.clone())?;
        lock(&screen).input_sink()
    }

    /// The [`Slot::index`] of extra screen `id`, if it is one.
    pub fn extra_index(&self, id: u64) -> Option<usize> {
        self.state()
            .extras
            .iter()
            .find(|e| e.id == id)
            .map(|e| e.slot)
    }

    /// While extra screen `id` exists, this upgrades: once it is gone from
    /// the OS, what the pen sink keeps for it can go. `None` if `id` is no
    /// extra screen now.
    pub fn extra_alive(&self, id: u64) -> Option<Weak<()>> {
        self.state()
            .extras
            .iter()
            .find(|e| e.id == id)
            .map(|e| e.alive.clone())
    }

    /// Capture of display `id` through its extra screen's own session,
    /// when `id` is an extra screen and it needs that (Linux).
    pub fn extra_capture(&self, id: u64) -> Option<Box<dyn ib_capture::ScreenSource>> {
        let screen = self
            .state()
            .extras
            .iter()
            .find(|e| e.id == id)
            .map(|e| e.screen.clone())?;
        lock(&screen).capture()
    }

    /// Makes `owner` an extra display as `wanted` describes, or changes
    /// its existing one to that (rotated, another kind or size). Each
    /// tablet gets a screen of its own while there is room. When every
    /// one is in use, `owner` takes one (see the module's description):
    /// the tablet that had it is moved to the main display in this model
    /// once its screen is reshaped for `owner`, or removed for a new one
    /// (also if making that one fails). If the reshape fails, it keeps its
    /// screen. Its running session learns it from
    /// [`still_shows`](Self::still_shows) once the server tells it the
    /// displays changed, and restarts its capture there: `taken` runs,
    /// without the state lock, as soon as that tablet lost the screen in
    /// this model, before the OS makes a new one. Returns its position in
    /// [`for_tablet`](Self::for_tablet); the caller switches to it.
    ///
    /// The OS makes or reshapes the screen without the state lock (GNOME
    /// asks the user first), so other sessions go on meanwhile. Of two
    /// requests at once for the same screen (the same tablet's, or the
    /// last one when every one is in use) the newer one wins: the older
    /// one fails. A new screen waits until the one made last at its place
    /// is gone ([`Slot::index`]): a place whose screen is still going is
    /// the last one picked.
    pub fn extend(
        &self,
        owner: Owner,
        wanted: ExtraScreen,
        taken: &dyn Fn(),
    ) -> anyhow::Result<usize> {
        let (width, height) = wanted.area;
        anyhow::ensure!(width > 0 && height > 0, "the tablet's size isn't known yet");
        anyhow::ensure!(
            self.backend.virtual_supported(),
            "using the tablet as an extra screen isn't available on this computer"
        );
        let id = self.make_extra(owner, wanted, taken)?;
        // The OS adds the display, and changes its shape, a moment later.
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            let found = self.for_tablet(owner).into_iter().position(|d| {
                d.id == id && (d.bounds.width >= d.bounds.height) == (width >= height)
            });
            if let Some(index) = found {
                return Ok(index);
            }
            if std::time::Instant::now() > deadline {
                self.stop_extending(owner);
                anyhow::bail!("the extra display didn't appear");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Reshapes `owner`'s extra screen, or makes a new one (or takes one,
    /// when every one is in use), and returns its id. The state lock is
    /// held only to decide and to put the result in place, never while
    /// the OS works. `taken` runs when another tablet lost its screen, as
    /// [`extend`](Self::extend) says.
    fn make_extra(
        &self,
        owner: Owner,
        wanted: ExtraScreen,
        taken: &dyn Fn(),
    ) -> anyhow::Result<u64> {
        // A screen removed for `owner`'s: the tablet that had it is told
        // before it goes from the OS (which can take a while).
        let drop_told = |gone: Option<Extra>| {
            if gone.as_ref().is_some_and(|g| g.owner != owner) {
                taken();
            }
            drop(gone);
        };
        let (request, same_kind, gone) = {
            let mut state = self.state();
            let (slot, _) = state.pick(owner, self.capacity(&state), |s| self.places.is_taken(s));
            state.requests += 1;
            let request = Request {
                slot,
                number: state.requests,
            };
            state.claims.insert(
                slot,
                Claim {
                    request: request.number,
                    owner,
                },
            );
            // Another kind is another display to the system: the old one
            // goes first, so its windows move back.
            match state.in_slot(slot) {
                Some(e) if e.made_for.sharp == wanted.sharp => {
                    (request, Some(e.screen.clone()), None)
                }
                _ => (request, None, state.clear_for(slot, owner)),
            }
        };
        // Declared before every state guard below, so it is dropped after
        // them.
        let _done = Done {
            displays: self,
            request,
        };
        drop_told(gone);
        if let Some(screen) = same_kind {
            if let Some(id) = self.reshape_extra(owner, &screen, wanted, request, taken)? {
                return Ok(id);
            }
            // A shape the display can't take means a new one, again the
            // old one first.
            let gone = {
                let mut state = self.state();
                state.ensure_newest(request)?;
                let still = state
                    .in_slot(request.slot)
                    .is_some_and(|e| Arc::ptr_eq(&e.screen, &screen));
                if still {
                    state.clear_for(request.slot, owner)
                } else {
                    None
                }
            };
            drop_told(gone);
            drop(screen);
        }
        // The screen made last at this place may still be going from the
        // OS (dropped by another request, a grace that ran out, a stopped
        // extra screen, or made for a request overtaken by this one): wait
        // until it is gone, so the backend never has two at one place.
        let lease = self.places.take(request.slot);
        self.state().ensure_newest(request)?;
        let slot = Slot {
            index: request.slot,
            owner,
        };
        let made = Placed {
            screen: self.backend.create(&wanted, slot)?,
            alive: Arc::new(()),
            _lease: lease,
        };
        let alive = Arc::downgrade(&made.alive);
        let (id, listing, own_input) = (made.id(), made.own_listing(), made.has_input_sink());
        let mut state = self.state();
        if let Err(e) = state.ensure_newest(request) {
            drop(state);
            drop(made);
            return Err(e);
        }
        let gone = state.clear_for(request.slot, owner);
        state.extras.push(Extra {
            screen: Arc::new(Mutex::new(made)),
            id,
            listing,
            own_input,
            alive,
            made_for: wanted,
            owner,
            slot: request.slot,
            since: request.number,
        });
        drop(state);
        drop_told(gone);
        Ok(id)
    }

    /// Reshapes `screen`, the extra screen in `request`'s slot when it
    /// came, for `owner` and hands it over (`taken` runs if another tablet
    /// had it). `None`: it can't take that shape.
    fn reshape_extra(
        &self,
        owner: Owner,
        screen: &Shared,
        wanted: ExtraScreen,
        request: Request,
        taken: &dyn Fn(),
    ) -> anyhow::Result<Option<u64>> {
        let mut locked = lock(screen);
        // Checked with the screen locked: a newer request reshapes it
        // after this one, never before.
        self.state().ensure_newest(request)?;
        let slot = Slot {
            index: request.slot,
            owner,
        };
        if !locked.reshape(&wanted, slot)? {
            return Ok(None);
        }
        let (id, listing, own_input) = (locked.id(), locked.own_listing(), locked.has_input_sink());
        let mut state = self.state();
        state.ensure_newest(request)?;
        let mut handed = false;
        let found = state
            .extras
            .iter()
            .position(|e| Arc::ptr_eq(&e.screen, screen));
        let gone = if let Some(at) = found {
            handed = state.extras[at].owner != owner;
            // Handed over while the old id is kept: the tablet losing the
            // screen is found showing it by that id.
            state.hand_over(request.slot, owner);
            let e = &mut state.extras[at];
            e.listing = listing;
            e.made_for = wanted;
            e.owner = owner;
            if handed {
                e.since = request.number;
            }
            // Windows may give it another number when its driver restarts
            // for a new shape.
            let old = std::mem::replace(&mut e.id, id);
            let choice = state.choice(owner);
            if old != id && choice.chosen == Some(old) {
                choice.chosen = Some(id);
            }
            None
        } else {
            // Removed meanwhile (its tablet left): it is still there for
            // this request.
            let gone = state.remove_slot(request.slot);
            state.extras.push(Extra {
                screen: screen.clone(),
                id,
                listing,
                own_input,
                alive: Arc::downgrade(&locked.alive),
                made_for: wanted,
                owner,
                slot: request.slot,
                since: request.number,
            });
            gone
        };
        drop(state);
        drop(locked);
        if handed || gone.as_ref().is_some_and(|g| g.owner != owner) {
            taken();
        }
        drop(gone);
        Ok(Some(id))
    }

    /// Removes `owner`'s extra display, if it has one. Windows on it move
    /// to the other displays.
    pub fn stop_extending(&self, owner: Owner) {
        let gone = self.state().remove_owned(owner);
        drop(gone);
    }

    /// Removes every extra display (the host stops). No session runs from
    /// now on: one whose task was stopped before it ended counts no
    /// longer. A request for an extra screen still with the OS gives up.
    pub fn stop_all(&self) {
        let mut state = self.state();
        let gone: Vec<Extra> = std::mem::take(&mut state.extras);
        state.going.extend(gone.iter().map(|e| e.id));
        for e in &gone {
            if let Some(t) = state.tablets.get_mut(&e.owner)
                && t.choice.chosen == Some(e.id)
            {
                t.choice.chosen = None;
            }
        }
        state.run += 1;
        state.claims.clear();
        for tablet in state.tablets.values_mut() {
            tablet.active = 0;
        }
        drop(state);
        drop(gone);
    }

    /// A session of `owner` begins. Returns the display it shows: the one
    /// it showed last, or the main display if that one is gone (unplugged,
    /// or the extra display was removed) or another tablet in session
    /// shows it. `None` only if the OS lists no display. The session ends
    /// when the returned [`InSession`] is dropped, also when its task is
    /// stopped.
    pub fn session_started(&'static self, owner: Owner) -> (Option<Display>, InSession) {
        let (chosen, run) = {
            let mut state = self.state();
            let run = state.run;
            let tablet = state.tablet(owner);
            tablet.active += 1;
            tablet.sessions += 1;
            (tablet.choice.chosen, run)
        };
        let session = InSession {
            displays: self,
            owner,
            run,
        };
        (self.shown_at_start(owner, chosen), session)
    }

    fn shown_at_start(&self, owner: Owner, chosen: Option<u64>) -> Option<Display> {
        let all = self.for_tablet(owner);
        let main = all.first().cloned();
        let Some(id) = chosen else {
            return main;
        };
        let mut state = self.state();
        let taken = state
            .tablets
            .iter()
            .any(|(o, t)| *o != owner && t.active > 0 && t.choice.chosen == Some(id));
        match all.into_iter().find(|d| d.id == id) {
            Some(shown) if !taken => Some(shown),
            found => {
                tracing::info!(
                    gone = found.is_none(),
                    taken,
                    "the display this tablet showed last is not free, showing the main one"
                );
                state.choice(owner).chosen = None;
                main
            }
        }
    }

    /// A session of `owner` in host run `run` ended: its extra display
    /// stays for a short while, then goes unless the same tablet started a
    /// session in between. Other tablets' extra screens stay.
    fn session_ended(&'static self, owner: Owner, run: u64) {
        let session = {
            let mut state = self.state();
            if state.run != run {
                // The host stopped since: it removed the extra screens and
                // ended the count.
                return;
            }
            let tablet = state.tablet(owner);
            tablet.active = tablet.active.saturating_sub(1);
            let session = tablet.sessions;
            state.remember(owner);
            if state.extra_of(owner).is_none() {
                return;
            }
            session
        };
        let grace = self.grace;
        let spawned = std::thread::Builder::new()
            .name("inkbridge-extra-display".into())
            .spawn(move || {
                std::thread::sleep(grace);
                let mut state = self.state();
                let back = state
                    .tablets
                    .get(&owner)
                    .is_some_and(|t| t.sessions != session || t.active > 0);
                if !back {
                    let gone = state.remove_owned(owner);
                    if gone.is_some() {
                        tracing::info!("the tablet didn't come back, removing its extra display");
                    }
                    drop(state);
                    drop(gone);
                }
            });
        if spawned.is_err() {
            self.stop_extending(owner);
        }
    }
}

/// A tablet's session as the display model counts it: it ends when this
/// is dropped, so a session whose task is aborted ends too.
#[must_use = "the session ends when this is dropped"]
pub struct InSession {
    displays: &'static Displays,
    owner: Owner,
    run: u64,
}

impl std::fmt::Debug for InSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InSession")
            .field("run", &self.run)
            .finish_non_exhaustive()
    }
}

impl InSession {
    /// The session reads its pen's last use with `last`, for the rule that
    /// takes the extra screen of the tablet whose pen was used longest ago.
    pub fn pen_used_by(&self, last: LastPenUse) {
        self.displays.state().tablet(self.owner).pen = Some(PenReader(last));
    }
}

impl Drop for InSession {
    fn drop(&mut self) {
        self.displays.session_ended(self.owner, self.run);
    }
}

fn describe(all: &[Display]) -> String {
    let lines: Vec<String> = all
        .iter()
        .enumerate()
        .map(|(i, d)| {
            format!(
                "{}: {}, {}x{}{}",
                i + 1,
                d.name,
                d.bounds.width,
                d.bounds.height,
                if d.primary { " (main)" } else { "" }
            )
        })
        .collect();
    lines.join("\n")
}

/// The main display alone, for OSes that list no others.
#[cfg(not(target_os = "macos"))]
fn main_only() -> Vec<Display> {
    vec![Display {
        id: 0,
        name: "Main display".into(),
        bounds: crate::platform::primary_display(),
        primary: true,
    }]
}

fn platform_backend() -> Box<dyn DisplayBackend> {
    #[cfg(target_os = "macos")]
    {
        Box::new(mac::Backend)
    }
    #[cfg(windows)]
    {
        Box::new(windows::Backend)
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        Box::new(linux::Backend)
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use super::{Display, DisplayBackend, ExtraScreen, Slot, VirtualScreen, mac_name, mac_serial};

    /// An extra screen per tablet, each with its tablet's own serial
    /// ([`mac_serial`]), so macOS keeps each tablet's arrangement.
    ///
    /// No guard against FB17797423 (ADR-0014 decision 10): the ignored
    /// test `each_of_two_virtual_displays_shows_its_own_after_one_comes_back`
    /// in `ib-capture` checks for it on a real Mac.
    pub struct Backend;

    struct Screen {
        display: ib_capture::MacVirtualDisplay,
        serial: u32,
    }

    impl VirtualScreen for Screen {
        fn id(&self) -> u64 {
            u64::from(self.display.id())
        }

        /// Another tablet's screen needs that tablet's serial: a new one.
        fn reshape(&mut self, wanted: &ExtraScreen, slot: Slot) -> anyhow::Result<bool> {
            if mac_serial(slot.owner, wanted.sharp) != self.serial {
                return Ok(false);
            }
            self.display
                .resize(wanted.area.0, wanted.area.1, wanted.step)?;
            Ok(true)
        }
    }

    impl DisplayBackend for Backend {
        fn list(&self) -> Vec<Display> {
            ib_capture::mac_displays()
        }

        fn can_choose(&self) -> bool {
            true
        }

        fn virtual_supported(&self) -> bool {
            ib_capture::MacVirtualDisplay::supported()
        }

        fn size_steps(&self) -> usize {
            ib_capture::SIZE_STEPS.len()
        }

        /// No fixed number: the host's session limit bounds it.
        fn max_screens(&self) -> usize {
            usize::MAX
        }

        fn create(
            &self,
            wanted: &ExtraScreen,
            slot: Slot,
        ) -> anyhow::Result<Box<dyn VirtualScreen>> {
            let (w, h) = wanted.area;
            let serial = mac_serial(slot.owner, wanted.sharp);
            let display = ib_capture::MacVirtualDisplay::new(
                &mac_name(slot.index),
                w,
                h,
                wanted.step,
                wanted.sharp,
                serial,
            )?;
            Ok(Box::new(Screen { display, serial }))
        }
    }
}

#[cfg(windows)]
mod windows {
    use super::{Display, DisplayBackend, ExtraScreen, Slot, VirtualScreen};

    /// An extra screen per monitor of the Virtual Display Driver: the
    /// slot's place picks the monitor and where it goes on the desktop.
    pub struct Backend;

    struct Screen(ib_capture::WindowsVirtualDisplay);

    impl VirtualScreen for Screen {
        fn id(&self) -> u64 {
            u64::from(self.0.id())
        }

        fn reshape(&mut self, wanted: &ExtraScreen, _slot: Slot) -> anyhow::Result<bool> {
            self.0
                .resize(wanted.area.0, wanted.area.1, wanted.picture)?;
            Ok(true)
        }
    }

    impl DisplayBackend for Backend {
        fn list(&self) -> Vec<Display> {
            match ib_capture::windows_displays() {
                Ok(all) if !all.is_empty() => all,
                Ok(_) => super::main_only(),
                Err(e) => {
                    tracing::warn!("could not list the displays: {e}");
                    super::main_only()
                }
            }
        }

        fn can_choose(&self) -> bool {
            true
        }

        fn virtual_supported(&self) -> bool {
            ib_capture::WindowsVirtualDisplay::supported()
        }

        /// The driver's monitors. An install by an older version has one
        /// until the first extra screen reloads the driver; until then a
        /// second tablet's extra screen fails and it shows a real display.
        fn max_screens(&self) -> usize {
            usize::try_from(ib_capture::VDD_MONITORS).unwrap_or(1)
        }

        fn create(
            &self,
            wanted: &ExtraScreen,
            slot: Slot,
        ) -> anyhow::Result<Box<dyn VirtualScreen>> {
            let (w, h) = wanted.area;
            Ok(Box::new(Screen(ib_capture::WindowsVirtualDisplay::new(
                slot.index,
                w,
                h,
                wanted.picture,
                wanted.sharp,
            )?)))
        }
    }
}

/// The id a GNOME extra screen at place `index` is listed under: the main
/// display is 0, and the screens that exist at once have different places.
#[cfg(any(all(target_os = "linux", feature = "wayland"), test))]
fn linux_extra_id(index: usize) -> u64 {
    1 + u64::try_from(index).unwrap_or(u64::MAX - 1)
}

#[cfg(not(any(target_os = "macos", windows)))]
mod linux {
    use super::{Display, DisplayBackend, ExtraScreen, Slot, VirtualScreen};

    /// The main display only; on GNOME (Wayland) a virtual monitor per
    /// tablet as its extra screen, each in a portal session of its own,
    /// with the tablet's own restore token, and with a uinput pen and
    /// touchscreen per place (see `crate::linux_sink`).
    pub struct Backend;

    #[cfg(all(target_os = "linux", feature = "wayland"))]
    struct Screen {
        monitor: crate::wayland::ExtraMonitor,
        id: u64,
    }

    #[cfg(all(target_os = "linux", feature = "wayland"))]
    impl VirtualScreen for Screen {
        fn id(&self) -> u64 {
            self.id
        }

        /// Another shape needs a new monitor. Another tablet may take it
        /// as it is: its token was saved when it was made.
        fn reshape(&mut self, wanted: &ExtraScreen, _slot: Slot) -> anyhow::Result<bool> {
            Ok(self.monitor.size() == wanted.area)
        }

        fn own_listing(&self) -> Option<(u32, u32)> {
            Some(self.monitor.size())
        }

        fn input_sink(&self) -> Option<Box<dyn ib_inject::PenSink>> {
            self.monitor.input_sink()
        }

        fn has_input_sink(&self) -> bool {
            self.monitor.has_input_sink()
        }

        fn capture(&self) -> Option<Box<dyn ib_capture::ScreenSource>> {
            Some(self.monitor.capture())
        }
    }

    impl DisplayBackend for Backend {
        fn list(&self) -> Vec<Display> {
            super::main_only()
        }

        fn can_choose(&self) -> bool {
            false
        }

        fn virtual_supported(&self) -> bool {
            #[cfg(all(target_os = "linux", feature = "wayland"))]
            {
                crate::wayland::extra_screen_supported()
            }
            #[cfg(not(all(target_os = "linux", feature = "wayland")))]
            {
                false
            }
        }

        /// One per tablet, as many as there are uinput pen sets for.
        fn max_screens(&self) -> usize {
            ib_inject::uinput_ids::EXTRA_SCREENS
        }

        fn create(
            &self,
            wanted: &ExtraScreen,
            slot: Slot,
        ) -> anyhow::Result<Box<dyn VirtualScreen>> {
            #[cfg(all(target_os = "linux", feature = "wayland"))]
            {
                let (w, h) = wanted.area;
                Ok(Box::new(Screen {
                    monitor: crate::wayland::ExtraMonitor::new(w, h, &slot.owner, slot.index)?,
                    id: super::linux_extra_id(slot.index),
                }))
            }
            #[cfg(not(all(target_os = "linux", feature = "wayland")))]
            {
                let _ = (wanted, slot);
                anyhow::bail!(
                    "using the tablet as an extra screen works on macOS, Windows and GNOME only so far"
                )
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;

    /// Displays the fake OS lists besides the main one: id and size.
    pub(crate) type Live = Arc<Mutex<Vec<(u64, (u32, u32))>>>;

    /// One main display, the real displays in `plugged`, and virtual
    /// displays, which show up in the list at once, as the OS lists them
    /// (macOS, Windows).
    #[derive(Default)]
    struct Fake {
        made: Arc<AtomicUsize>,
        live: Live,
        plugged: Live,
        refuse: Refuse,
        hold: Hold,
        renumber: Renumber,
        /// Holds the next reshape of a screen it made.
        hold_reshape: Hold,
        /// Set: the screens it makes have input of their own.
        own_input: Arc<AtomicBool>,
        /// How many virtual displays it can have at once (0: one).
        screens: Screens,
        /// The slots it made or reshaped a display for, in order.
        slots: Arc<Mutex<Vec<Slot>>>,
        /// The ids of the screens whose own input got a pen sample.
        inputs: Inputs,
        /// Holds the next drop of a screen it made, as removing a display
        /// takes the OS a while.
        hold_drop: Hold,
        places: OsPlaces,
        /// Set: a screen can't be reshaped for another tablet, as on macOS,
        /// where it has its tablet's serial.
        per_owner: Arc<AtomicBool>,
    }

    /// The places ([`Slot::index`]) with a virtual display being made or
    /// not yet gone, and how often one was made where one already was.
    #[derive(Clone, Default)]
    struct OsPlaces {
        taken: Arc<Mutex<Vec<usize>>>,
        twice: Arc<AtomicUsize>,
    }

    impl OsPlaces {
        fn take(&self, index: usize) {
            let mut taken = self.taken.lock().unwrap();
            if taken.contains(&index) {
                self.twice.fetch_add(1, Ordering::SeqCst);
            }
            taken.push(index);
        }
        fn free(&self, index: usize) {
            let mut taken = self.taken.lock().unwrap();
            if let Some(at) = taken.iter().position(|&i| i == index) {
                taken.remove(at);
            }
        }
    }

    /// Waits as [`Hold`] says, if it is set.
    fn wait_on(hold: &Hold) {
        let held = hold.lock().unwrap().take();
        if let Some((asked, answer)) = held {
            asked.send(()).unwrap();
            let _ = answer.recv();
        }
    }

    /// How many virtual displays the fake OS can have at once (0: one).
    pub(crate) type Screens = Arc<AtomicUsize>;

    /// The ids of the virtual displays whose own input got a pen sample.
    pub(crate) type Inputs = Arc<Mutex<Vec<u64>>>;

    /// A virtual display's own input: notes the display's id per sample.
    struct OwnInput {
        id: u64,
        inputs: Inputs,
    }

    impl ib_inject::PenSink for OwnInput {
        fn name(&self) -> &'static str {
            "fake-own-input"
        }
        fn features(&self) -> ib_protocol::PenFeatures {
            ib_protocol::PenFeatures::default()
        }
        fn emit(
            &mut self,
            _: &ib_protocol::PenSample,
            _: ib_geometry::DesktopPoint,
        ) -> Result<(), ib_inject::InjectError> {
            self.inputs.lock().unwrap().push(self.id);
            Ok(())
        }
        fn release(&mut self) -> Result<(), ib_inject::InjectError> {
            Ok(())
        }
    }

    /// Set: the next virtual display the fake OS makes waits, as GNOME's
    /// dialog does. It says so on the first channel and goes on when the
    /// second one gets a message (or closes).
    pub(crate) type Hold = Arc<Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>>;

    /// Set: the fake OS refuses to make or reshape a virtual display.
    pub(crate) type Refuse = Arc<AtomicBool>;

    /// Set: a virtual display the fake OS reshapes gets a new id, as
    /// Windows may give it when its driver restarts.
    pub(crate) type Renumber = Arc<AtomicBool>;

    struct FakeScreen {
        id: u64,
        live: Live,
        refuse: Refuse,
        renumber: Renumber,
        /// Holds its next reshape, as [`Hold`] does a create.
        hold: Hold,
        /// It has input of its own, as on Linux.
        own_input: bool,
        slots: Arc<Mutex<Vec<Slot>>>,
        inputs: Inputs,
        /// Its place, freed once it is gone.
        index: usize,
        places: OsPlaces,
        hold_drop: Hold,
        /// The tablet it was made for, and whether it stays that tablet's
        /// ([`Fake::per_owner`]).
        owner: Owner,
        per_owner: bool,
    }

    impl VirtualScreen for FakeScreen {
        fn id(&self) -> u64 {
            self.id
        }
        fn reshape(&mut self, wanted: &ExtraScreen, slot: Slot) -> anyhow::Result<bool> {
            self.slots.lock().unwrap().push(slot);
            if self.per_owner && slot.owner != self.owner {
                return Ok(false);
            }
            wait_on(&self.hold);
            anyhow::ensure!(!self.refuse.load(Ordering::SeqCst), "refused");
            let id = if self.renumber.load(Ordering::SeqCst) {
                self.id + 1000
            } else {
                self.id
            };
            for d in self
                .live
                .lock()
                .unwrap()
                .iter_mut()
                .filter(|d| d.0 == self.id)
            {
                *d = (id, wanted.area);
            }
            self.id = id;
            Ok(true)
        }
        fn input_sink(&self) -> Option<Box<dyn ib_inject::PenSink>> {
            self.own_input.then(|| {
                Box::new(OwnInput {
                    id: self.id,
                    inputs: self.inputs.clone(),
                }) as Box<dyn ib_inject::PenSink>
            })
        }
        fn has_input_sink(&self) -> bool {
            self.own_input
        }
    }

    impl Drop for FakeScreen {
        fn drop(&mut self) {
            wait_on(&self.hold_drop);
            self.live.lock().unwrap().retain(|d| d.0 != self.id);
            self.places.free(self.index);
        }
    }

    fn display(id: u64, (width, height): (u32, u32), primary: bool) -> Display {
        Display {
            id,
            name: if primary { "Main" } else { "Other" }.into(),
            bounds: Region {
                x: 0,
                y: 0,
                width,
                height,
            },
            primary,
        }
    }

    impl DisplayBackend for Fake {
        fn list(&self) -> Vec<Display> {
            let mut all = vec![display(1, (3000, 2000), true)];
            for &(id, size) in self.plugged.lock().unwrap().iter() {
                all.push(display(id, size, false));
            }
            for &(id, size) in self.live.lock().unwrap().iter() {
                all.push(display(id, size, false));
            }
            all
        }
        fn can_choose(&self) -> bool {
            true
        }
        fn virtual_supported(&self) -> bool {
            true
        }
        fn size_steps(&self) -> usize {
            6
        }
        fn max_screens(&self) -> usize {
            self.screens.load(Ordering::SeqCst).max(1)
        }
        fn create(
            &self,
            wanted: &ExtraScreen,
            slot: Slot,
        ) -> anyhow::Result<Box<dyn VirtualScreen>> {
            self.slots.lock().unwrap().push(slot);
            self.places.take(slot.index);
            wait_on(&self.hold);
            if self.refuse.load(Ordering::SeqCst) {
                self.places.free(slot.index);
                anyhow::bail!("refused");
            }
            let id = 100 + self.made.fetch_add(1, Ordering::SeqCst) as u64;
            self.live.lock().unwrap().push((id, wanted.area));
            Ok(Box::new(FakeScreen {
                id,
                live: self.live.clone(),
                refuse: self.refuse.clone(),
                renumber: self.renumber.clone(),
                hold: self.hold_reshape.clone(),
                own_input: self.own_input.load(Ordering::SeqCst),
                slots: self.slots.clone(),
                inputs: self.inputs.clone(),
                index: slot.index,
                places: self.places.clone(),
                hold_drop: self.hold_drop.clone(),
                owner: slot.owner,
                per_owner: self.per_owner.load(Ordering::SeqCst),
            }))
        }
    }

    fn wanted(area: (u32, u32), sharp: bool) -> ExtraScreen {
        ExtraScreen {
            viewport: area,
            area,
            picture: area,
            sharp,
            step: 0,
        }
    }

    /// Two tablets.
    const A: Owner = ib_transport::Fingerprint([0xa; 32]);
    const B: Owner = ib_transport::Fingerprint([0xb; 32]);

    /// A second real display, plugged in.
    const SECOND: u64 = 2;

    /// How the server's tests steer the fake OS.
    pub(crate) struct Switches {
        /// The real displays plugged in besides the main one.
        pub(crate) plugged: Live,
        /// Set: virtual displays are refused.
        pub(crate) refuse: Refuse,
        /// Set: a reshaped virtual display gets a new id.
        pub(crate) renumber: Renumber,
        /// Set: the next virtual display made waits.
        pub(crate) hold: Hold,
        /// How many virtual displays it can have at once (0: one).
        pub(crate) screens: Screens,
        /// Set: the virtual displays it makes have input of their own.
        pub(crate) own_input: Arc<AtomicBool>,
        /// The ids of the virtual displays whose own input got a pen
        /// sample.
        pub(crate) inputs: Inputs,
    }

    /// The display model over a fake OS (for the server's tests): a main
    /// display of 3000x2000, the real displays plugged in as the returned
    /// switches say (`plugged` at first), and virtual displays that show up
    /// at once.
    pub(crate) fn fake(plugged: &[(u64, (u32, u32))]) -> (&'static Displays, Switches) {
        let fake = Fake::default();
        fake.plugged.lock().unwrap().extend_from_slice(plugged);
        let switches = Switches {
            plugged: fake.plugged.clone(),
            refuse: fake.refuse.clone(),
            renumber: fake.renumber.clone(),
            hold: fake.hold.clone(),
            screens: fake.screens.clone(),
            own_input: fake.own_input.clone(),
            inputs: fake.inputs.clone(),
        };
        (
            Box::leak(Box::new(Displays::new(
                Box::new(fake),
                Duration::from_millis(50),
            ))),
            switches,
        )
    }

    /// The tablet leaves its extra screen for the second display, and the
    /// OS lists the removed screen a moment longer (macOS does): the menu
    /// sent then leaves it out, so it can't be chosen. Once the OS no
    /// longer lists it, a display that gets that id again is offered.
    #[test]
    fn a_removed_extra_screen_the_os_still_lists_is_not_offered() {
        let (d, os) = fake(&[(SECOND, (1920, 1080))]);
        let (_, _session) = d.session_started(A);
        let index = d.extend(A, wanted((1920, 1200), false), &|| {}).unwrap();
        let extra = d.switch(A, index).unwrap().id;
        let second = d.for_tablet(A).iter().position(|x| x.id == SECOND).unwrap();
        d.switch(A, second).unwrap();
        d.stop_extending(A);
        os.plugged.lock().unwrap().push((extra, (1920, 1200)));

        let ids = |d: &Displays| d.for_tablet(A).iter().map(|x| x.id).collect::<Vec<_>>();
        assert_eq!(ids(d), [1, SECOND]);
        assert!(d.switch_to(A, extra).is_err());
        assert!(!d.connected(extra));

        os.plugged.lock().unwrap().retain(|x| x.0 != extra);
        assert_eq!(ids(d), [1, SECOND]);
        os.plugged.lock().unwrap().push((extra, (1920, 1200)));
        assert_eq!(ids(d), [1, SECOND, extra], "a display plugged in later");
    }

    /// The display model over a fake OS with a second display, how many
    /// virtual displays it made, and the switch that makes it refuse them.
    fn displays(grace: Duration) -> (&'static Displays, Arc<AtomicUsize>, Refuse) {
        let fake = Fake::default();
        fake.plugged.lock().unwrap().push((SECOND, (1920, 1080)));
        let made = fake.made.clone();
        let refuse = fake.refuse.clone();
        (
            Box::leak(Box::new(Displays::new(Box::new(fake), grace))),
            made,
            refuse,
        )
    }

    /// The display model over a fake OS with a second display, its
    /// virtual displays as listed, and how many it made. The first one it
    /// makes waits: `asked` gets a message when it starts and it goes on
    /// once `answer` sends one.
    struct Held {
        d: &'static Displays,
        made: Arc<AtomicUsize>,
        live: Live,
        slots: Arc<Mutex<Vec<Slot>>>,
        /// How often a screen was made at a place another one still had.
        twice: Arc<AtomicUsize>,
        asked: mpsc::Receiver<()>,
        answer: mpsc::Sender<()>,
    }

    fn held() -> Held {
        let fake = Fake::default();
        fake.plugged.lock().unwrap().push((SECOND, (1920, 1080)));
        let (asked_tx, asked) = mpsc::channel();
        let (answer, answer_rx) = mpsc::channel();
        *fake.hold.lock().unwrap() = Some((asked_tx, answer_rx));
        Held {
            made: fake.made.clone(),
            live: fake.live.clone(),
            slots: fake.slots.clone(),
            twice: fake.places.twice.clone(),
            d: Box::leak(Box::new(Displays::new(
                Box::new(fake),
                Duration::from_secs(60),
            ))),
            asked,
            answer,
        }
    }

    /// Runs `work` on a thread of its own and fails if it doesn't finish
    /// within two seconds (it waits for a lock it shouldn't).
    fn promptly(work: impl FnOnce() + Send + 'static) {
        let (done, finished) = mpsc::channel();
        std::thread::spawn(move || {
            work();
            done.send(()).unwrap();
        });
        finished
            .recv_timeout(Duration::from_secs(2))
            .expect("held up while the OS made the extra screen");
    }

    /// GNOME waits for the user to answer its dialog before it makes the
    /// extra screen: meanwhile the other tablets' sessions start and end,
    /// and the pen asks which display is the extra one, without waiting.
    #[test]
    fn making_the_extra_screen_holds_up_no_one_else() {
        let h = held();
        let d = h.d;
        let (_, a) = d.session_started(A);
        let (_, b) = d.session_started(B);
        d.switch(B, 1).unwrap();
        let making = std::thread::spawn(move || d.extend(A, wanted((1920, 1200), false), &|| {}));
        h.asked.recv().unwrap();

        promptly(move || {
            drop(b);
            let (shown, _b) = d.session_started(B);
            assert_eq!(shown.map(|s| s.id), Some(SECOND));
            assert!(!d.is_extra(SECOND) && !d.is_extra(100));
            assert!(!d.extra_taken(B));
            assert_eq!(d.extra_input_sink(100).map(|_| ()), None);
            assert_eq!(d.all().len(), 2);
        });

        h.answer.send(()).unwrap();
        let index = making.join().unwrap().unwrap();
        assert_eq!(d.switch(A, index).unwrap().id, 100);
        assert!(d.is_extra(100));
        drop(a);
    }

    /// While the OS reshapes the extra screen for B (Windows can take
    /// seconds), A's session can still look up how the pen reaches it: a
    /// screen without input of its own isn't locked for that.
    #[test]
    fn routing_the_pen_waits_for_no_reshape() {
        let fake = Fake::default();
        let (asked_tx, asked) = mpsc::channel();
        let (answer, answer_rx) = mpsc::channel();
        let hold = fake.hold_reshape.clone();
        let d: &'static Displays = Box::leak(Box::new(Displays::new(
            Box::new(fake),
            Duration::from_secs(60),
        )));
        let index = d.extend(A, wanted((1920, 1200), false), &|| {}).unwrap();
        let extra = d.switch(A, index).unwrap().id;
        *hold.lock().unwrap() = Some((asked_tx, answer_rx));
        let taking = std::thread::spawn(move || d.extend(B, wanted((2560, 1600), false), &|| {}));
        asked.recv().unwrap();

        promptly(move || {
            assert!(d.is_extra(extra));
            assert!(d.extra_input_sink(extra).is_none());
        });

        answer.send(()).unwrap();
        taking.join().unwrap().unwrap();
    }

    /// A screen with input of its own (Linux) passes it on.
    #[test]
    fn the_extra_screens_own_input_is_passed_on() {
        let fake = Fake::default();
        fake.own_input.store(true, Ordering::SeqCst);
        let d: &'static Displays = Box::leak(Box::new(Displays::new(
            Box::new(fake),
            Duration::from_secs(60),
        )));
        assert!(d.extra_input_sink(100).is_none(), "no extra screen yet");
        d.extend(A, wanted((1920, 1200), false), &|| {}).unwrap();
        assert!(d.extra_input_sink(100).is_some());
        // Reshaped in place, it keeps it.
        d.extend(A, wanted((1200, 1920), false), &|| {}).unwrap();
        assert!(d.extra_input_sink(100).is_some());
    }

    /// A asks for the extra screen and the OS takes its time; B asks
    /// meanwhile and gets it. A's screen, once made, is dropped and A's
    /// request fails. B's is made only after that: one place, one screen.
    #[test]
    fn a_newer_request_wins_over_one_in_flight() {
        let h = held();
        let d = h.d;
        let (_, _a) = d.session_started(A);
        let (_, _b) = d.session_started(B);
        let making = std::thread::spawn(move || d.extend(A, wanted((1920, 1200), false), &|| {}));
        h.asked.recv().unwrap();

        let taking = std::thread::spawn(move || d.extend(B, wanted((2560, 1600), false), &|| {}));
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(h.slots.lock().unwrap().len(), 1, "B's waits for A's");
        h.answer.send(()).unwrap();
        making.join().unwrap().unwrap_err();
        let index = taking.join().unwrap().unwrap();
        let extra = d.switch(B, index).unwrap().id;

        assert_eq!(h.twice.load(Ordering::SeqCst), 0);
        assert_eq!(h.made.load(Ordering::SeqCst), 2);
        assert_eq!(*h.live.lock().unwrap(), vec![(extra, (2560, 1600))]);
        assert_eq!(d.extra_screen(B).map(|e| e.area), Some((2560, 1600)));
        assert_eq!(d.extra_screen(A), None);
        assert!(d.still_shows(B, Some(extra)));
        assert_eq!(d.chosen(A), None);
    }

    /// The host stops while the OS makes the extra screen: the screen
    /// is dropped once made.
    #[test]
    fn a_host_stop_drops_an_extra_screen_still_being_made() {
        let h = held();
        let d = h.d;
        let making = std::thread::spawn(move || d.extend(A, wanted((1920, 1200), false), &|| {}));
        h.asked.recv().unwrap();
        d.stop_all();
        h.answer.send(()).unwrap();
        making.join().unwrap().unwrap_err();
        assert!(h.live.lock().unwrap().is_empty());
        assert_eq!(d.extra_screen(A), None);
    }

    /// A folder of the test's own for the remembered choices.
    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("ib-displays-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_extra_screen_is_listed_under_its_name_and_reshaped_in_place() {
        let (d, made, _) = displays(Duration::from_secs(60));
        let index = d.extend(A, wanted((1920, 1200), false), &|| {}).unwrap();
        let shown = d.switch(A, index).unwrap();
        assert_eq!(shown.name, EXTRA_NAME);
        // Rotated: the same display takes the new shape.
        let index = d.extend(A, wanted((1200, 1920), false), &|| {}).unwrap();
        assert_eq!(d.for_tablet(A)[index].bounds.height, 1920);
        assert_eq!(made.load(Ordering::SeqCst), 1);
        // The other kind is a new display; the old one is no longer shown.
        d.extend(A, wanted((1920, 1088), true), &|| {}).unwrap();
        assert_eq!(made.load(Ordering::SeqCst), 2);
        assert_eq!(d.chosen(A), None);
    }

    #[test]
    fn each_tablet_shows_its_own_display() {
        let (d, _, _) = displays(Duration::from_secs(60));
        let (_, _a) = d.session_started(A);
        let second = d.switch(A, 1).unwrap();
        assert_eq!(second.id, SECOND);
        let (b, _b) = d.session_started(B);
        assert!(b.unwrap().primary, "B never chose: the main display");
        assert_eq!((d.current(A), d.current(B)), (1, 0));
        d.switch(B, 0).unwrap();
        assert_eq!(d.chosen(A), Some(SECOND), "B's choice leaves A's alone");
    }

    #[test]
    fn another_tablets_extra_screen_is_not_in_the_list() {
        let (d, _, _) = displays(Duration::from_secs(60));
        let (_, _a) = d.session_started(A);
        let (_, _b) = d.session_started(B);
        let index = d.extend(A, wanted((1920, 1200), false), &|| {}).unwrap();
        d.switch(A, index).unwrap();
        assert_eq!(d.for_tablet(A).len(), 3);
        assert_eq!(d.for_tablet(B).len(), 2);
        assert!(d.for_tablet(B).iter().all(|d| d.name != EXTRA_NAME));
        assert_eq!(d.all().len(), 3, "the host lists it");
        assert_eq!(
            (d.extra_screen(A).is_some(), d.extra_screen(B)),
            (true, None)
        );
    }

    #[test]
    fn the_newer_request_takes_the_extra_screen() {
        let (d, made, _) = displays(Duration::from_secs(60));
        let (_, _a) = d.session_started(A);
        let (_, _b) = d.session_started(B);
        let index = d.extend(A, wanted((1920, 1200), false), &|| {}).unwrap();
        let extra = d.switch(A, index).unwrap().id;
        d.set_extend_wanted(A, true);
        assert!(
            d.extra_taken(B),
            "A is in session: B doesn't take it on its own"
        );
        assert!(d.still_shows(A, Some(extra)));

        let index = d.extend(B, wanted((2560, 1600), false), &|| {}).unwrap();
        d.switch(B, index).unwrap();
        assert_eq!(made.load(Ordering::SeqCst), 1, "one extra screen, reshaped");
        assert_eq!(d.extra_screen(B).map(|e| e.area), Some((2560, 1600)));
        assert_eq!(d.extra_screen(A), None);
        assert_eq!(d.chosen(A), None, "A moves to the main display");
        assert!(!d.extend_wanted(A));
        assert_eq!(d.current(A), 0);
        // A's running session, still on the extra screen, must move.
        assert!(!d.still_shows(A, Some(extra)));
        assert!(d.still_shows(A, None));
        assert!(d.still_shows(B, Some(extra)));
        // A leaving doesn't remove B's extra screen.
        d.stop_extending(A);
        assert!(d.extra_screen(B).is_some());
    }

    /// Windows may number the extra screen anew when it reshapes it (its
    /// driver restarts for a new shape): the model follows, for the tablet
    /// taking it and for the tablet rotating it.
    #[test]
    fn a_reshape_that_renumbers_the_extra_screen_is_followed() {
        let fake = Fake::default();
        let renumber = fake.renumber.clone();
        let d: &'static Displays = Box::leak(Box::new(Displays::new(
            Box::new(fake),
            Duration::from_secs(60),
        )));
        let (_, _a) = d.session_started(A);
        let (_, _b) = d.session_started(B);
        let index = d.extend(A, wanted((1920, 1200), false), &|| {}).unwrap();
        let old = d.switch(A, index).unwrap().id;
        renumber.store(true, Ordering::SeqCst);

        let index = d.extend(B, wanted((2560, 1600), false), &|| {}).unwrap();
        let taken = d.switch(B, index).unwrap();
        assert_ne!(taken.id, old);
        assert_eq!(taken.name, EXTRA_NAME);
        assert!(d.is_extra(taken.id) && !d.is_extra(old));
        assert!(d.still_shows(B, Some(taken.id)));
        assert!(!d.still_shows(A, Some(old)) && d.still_shows(A, None));

        // B rotates: its choice follows the new number at once.
        let index = d.extend(B, wanted((1600, 2560), false), &|| {}).unwrap();
        let rotated = &d.for_tablet(B)[index];
        assert_ne!(rotated.id, taken.id);
        assert_eq!(rotated.name, EXTRA_NAME);
        assert_eq!(d.chosen(B), Some(rotated.id));
        assert!(d.still_shows(B, Some(rotated.id)));
    }

    /// B takes A's extra screen: `taken` runs once, when A has lost it in
    /// the model. A reshaping its own screen runs it not.
    #[test]
    fn taken_runs_when_another_tablet_loses_the_extra_screen() {
        let (d, _, _) = displays(Duration::from_secs(60));
        let count = AtomicUsize::new(0);
        let taken = || {
            count.fetch_add(1, Ordering::SeqCst);
        };
        d.extend(A, wanted((1920, 1200), false), &taken).unwrap();
        d.extend(A, wanted((1200, 1920), false), &taken).unwrap();
        d.extend(A, wanted((1920, 1088), true), &taken).unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 0, "A's own screen");
        d.extend(B, wanted((2560, 1600), true), &taken).unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 1, "reshaped for B");
        d.extend(A, wanted((1920, 1200), false), &taken).unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 2, "a new kind for A");
    }

    /// On macOS a screen keeps its tablet's serial, so it can't be
    /// reshaped for another tablet. B taking A's screen gets a new one,
    /// made for B once A's is gone, and A is told once.
    #[test]
    fn a_screen_kept_per_tablet_is_made_anew_for_the_tablet_taking_it() {
        let fake = Fake::default();
        fake.per_owner.store(true, Ordering::SeqCst);
        let (made, slots, twice) = (
            fake.made.clone(),
            fake.slots.clone(),
            fake.places.twice.clone(),
        );
        let d: &'static Displays = Box::leak(Box::new(Displays::new(
            Box::new(fake),
            Duration::from_secs(60),
        )));
        let (_, _a) = d.session_started(A);
        let (_, _b) = d.session_started(B);
        let index = d.extend(A, wanted((1920, 1200), false), &|| {}).unwrap();
        let old = d.switch(A, index).unwrap().id;
        d.extend(A, wanted((1200, 1920), false), &|| {}).unwrap();
        assert_eq!(made.load(Ordering::SeqCst), 1, "A rotating keeps it");

        let told = AtomicUsize::new(0);
        let index = d
            .extend(B, wanted((2560, 1600), false), &|| {
                told.fetch_add(1, Ordering::SeqCst);
            })
            .unwrap();
        let taken = d.switch(B, index).unwrap();
        assert_eq!(made.load(Ordering::SeqCst), 2, "a new screen for B");
        assert_eq!(
            slots.lock().unwrap().last(),
            Some(&Slot { index: 0, owner: B })
        );
        assert_ne!(taken.id, old);
        assert_eq!(taken.name, EXTRA_NAME);
        assert!(!d.is_extra(old));
        assert_eq!(told.load(Ordering::SeqCst), 1);
        assert!(!d.still_shows(A, Some(old)) && d.still_shows(A, None));
        assert!(!d.extend_wanted(A));
        assert_eq!(twice.load(Ordering::SeqCst), 0, "A's went before B's");
    }

    #[test]
    fn each_tablet_and_kind_has_a_mac_serial_of_its_own() {
        let serials: HashSet<u32> = [(A, false), (A, true), (B, false), (B, true)]
            .into_iter()
            .map(|(o, sharp)| mac_serial(o, sharp))
            .collect();
        assert_eq!(serials.len(), 4);
        // From the fingerprint's first bytes, so the same in every run and
        // build, and macOS finds the arrangement it kept.
        let mut bytes = [0u8; 32];
        bytes[..4].copy_from_slice(&[0x12, 0x34, 0x56, 0x79]);
        let fp = ib_transport::Fingerprint(bytes);
        assert_eq!(mac_serial(fp, false), 0x1234_5678);
        assert_eq!(mac_serial(fp, true), 0x1234_5679);
        let zero = ib_transport::Fingerprint([0; 32]);
        assert_eq!((mac_serial(zero, false), mac_serial(zero, true)), (2, 3));
    }

    #[test]
    fn a_second_mac_screen_is_told_apart_by_its_name() {
        assert_eq!(mac_name(0), "Inkbridge tablet");
        assert_eq!(mac_name(1), "Inkbridge tablet 2");
    }

    /// B asks for A's extra screen as the other kind: A's screen goes
    /// first, and A is told before the OS has made B's (GNOME's dialog
    /// may wait for the user).
    #[test]
    fn the_tablet_losing_the_extra_screen_is_told_before_a_new_one_is_made() {
        let fake = Fake::default();
        let hold = fake.hold.clone();
        let d: &'static Displays = Box::leak(Box::new(Displays::new(
            Box::new(fake),
            Duration::from_secs(60),
        )));
        let (_, _a) = d.session_started(A);
        let (_, _b) = d.session_started(B);
        let index = d.extend(A, wanted((1920, 1200), false), &|| {}).unwrap();
        let old = d.switch(A, index).unwrap().id;
        let (asked_tx, asked) = mpsc::channel();
        let (answer, answer_rx) = mpsc::channel();
        *hold.lock().unwrap() = Some((asked_tx, answer_rx));
        let (told_tx, told) = mpsc::channel();
        let taking = std::thread::spawn(move || {
            d.extend(B, wanted((2560, 1600), true), &|| {
                told_tx.send(()).unwrap();
            })
        });

        told.recv_timeout(Duration::from_secs(2))
            .expect("A not told");
        asked.recv().unwrap();
        assert!(!d.still_shows(A, Some(old)) && d.still_shows(A, None));
        assert!(!d.is_extra(old));

        answer.send(()).unwrap();
        let index = taking.join().unwrap().unwrap();
        assert_eq!(d.switch(B, index).unwrap().name, EXTRA_NAME);
        assert!(told.try_recv().is_err(), "told once");
    }

    /// B asks for A's extra screen and the OS refuses. A reshape that
    /// fails leaves A its screen. A new kind removes A's screen first, so
    /// when making the new one fails, A shows the main display and B has
    /// no extra screen.
    #[test]
    fn a_failed_take_leaves_the_model_whole() {
        let (d, made, refuse) = displays(Duration::from_secs(60));
        let (_, _a) = d.session_started(A);
        let (_, _b) = d.session_started(B);
        let index = d.extend(A, wanted((1920, 1200), false), &|| {}).unwrap();
        let extra = d.switch(A, index).unwrap().id;
        d.set_extend_wanted(A, true);
        refuse.store(true, Ordering::SeqCst);

        d.extend(B, wanted((2560, 1600), false), &|| {})
            .unwrap_err();
        assert_eq!(d.extra_screen(A).map(|e| e.area), Some((1920, 1200)));
        assert_eq!(d.extra_screen(B), None);
        assert!(d.extend_wanted(A));
        assert!(d.still_shows(A, Some(extra)), "A keeps its screen");

        d.extend(B, wanted((2560, 1600), true), &|| {}).unwrap_err();
        assert_eq!(made.load(Ordering::SeqCst), 1, "no new screen");
        assert_eq!((d.extra_screen(A), d.extra_screen(B)), (None, None));
        assert!(!d.extend_wanted(A));
        assert!(!d.still_shows(A, Some(extra)), "A must move");
        assert!(d.still_shows(A, None));
    }

    /// A tablet's menu entry is resolved by the display's id, not its
    /// place in today's list: a display unplugged since the list was sent
    /// is refused, and the tablet showing it must move.
    #[test]
    fn a_display_chosen_from_an_old_list_is_found_by_its_id() {
        let fake = Fake::default();
        fake.plugged.lock().unwrap().push((SECOND, (1920, 1080)));
        fake.plugged.lock().unwrap().push((3, (1280, 1024)));
        let plugged = fake.plugged.clone();
        let d: &'static Displays = Box::leak(Box::new(Displays::new(
            Box::new(fake),
            Duration::from_secs(60),
        )));
        assert_eq!(d.switch_to(A, 3).unwrap().id, 3);
        assert!(d.still_shows(A, Some(3)));
        // The second display goes: the third is still found by its id.
        plugged.lock().unwrap().retain(|p| p.0 != SECOND);
        assert_eq!(d.switch_to(B, 3).unwrap().id, 3);
        plugged.lock().unwrap().retain(|p| p.0 != 3);
        assert!(!d.still_shows(A, Some(3)), "unplugged");
        assert!(d.switch_to(A, 3).is_err());
    }

    #[test]
    fn a_display_another_tablet_in_session_shows_is_taken() {
        let (d, _, _) = displays(Duration::from_secs(60));
        let (_, b) = d.session_started(B);
        d.switch(B, 1).unwrap();
        drop(b);
        let (_, _a) = d.session_started(A);
        d.switch(A, 1).unwrap();
        // B comes back while A shows its display: B mirrors the main one.
        let (b, _b) = d.session_started(B);
        assert!(b.unwrap().primary);
        assert_eq!(d.chosen(B), None);
        assert_eq!(d.chosen(A), Some(SECOND));
    }

    /// Waits up to a few seconds for `done`, as the grace runs on a
    /// thread of its own.
    fn eventually(done: impl Fn() -> bool) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !done() {
            if std::time::Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }

    #[test]
    fn a_session_starting_within_the_grace_keeps_the_extra_screen() {
        let (d, _, _) = displays(Duration::from_millis(100));
        let (_, a) = d.session_started(A);
        d.extend(A, wanted((1920, 1200), false), &|| {}).unwrap();
        drop(a);
        let (_, a) = d.session_started(A); // the tablet came back
        std::thread::sleep(Duration::from_millis(250));
        assert!(d.extra_screen(A).is_some());
        drop(a);
        assert!(
            eventually(|| d.extra_screen(A).is_none()),
            "nobody came back"
        );
    }

    #[test]
    fn another_tablet_coming_does_not_keep_the_extra_screen() {
        let (d, _, _) = displays(Duration::from_millis(100));
        let (_, a) = d.session_started(A);
        d.extend(A, wanted((1920, 1200), false), &|| {}).unwrap();
        drop(a);
        let (b, _b) = d.session_started(B);
        assert!(b.unwrap().primary, "B shows the main display");
        assert!(
            eventually(|| d.extra_screen(A).is_none()),
            "A didn't come back"
        );
        assert_eq!(d.all().len(), 2);
    }

    /// The host stops while A is in session and its task is aborted
    /// before the session ends: the next run doesn't count A as in
    /// session, also when A's session ends late.
    #[test]
    fn a_session_cut_off_by_a_host_stop_counts_no_longer() {
        let (d, _, _) = displays(Duration::from_millis(100));
        let (_, cut_off) = d.session_started(A);
        d.switch(A, 1).unwrap();
        d.stop_all();

        // Next run: B may show the second display A showed.
        let (_, b) = d.session_started(B);
        d.switch(B, 1).unwrap();
        drop(b);
        let (b, _b) = d.session_started(B);
        assert_eq!(b.map(|s| s.id), Some(SECOND), "A is not in session");
        // A comes back and is the extra screen. The old session ending
        // late changes nothing.
        let (_, a) = d.session_started(A);
        d.extend(A, wanted((1920, 1200), false), &|| {}).unwrap();
        drop(cut_off);
        assert!(d.extra_taken(B));
        drop(a);
        assert!(!d.extra_taken(B), "A left: B could take it");
        assert!(
            eventually(|| d.extra_screen(A).is_none()),
            "A left: its extra screen goes"
        );
    }

    #[test]
    fn a_session_ends_when_its_task_is_aborted() {
        let (d, _, _) = displays(Duration::from_millis(100));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            let task = tokio::spawn(async move {
                let (_, _in_session) = d.session_started(A);
                d.extend(A, wanted((1920, 1200), false), &|| {}).unwrap();
                std::future::pending::<()>().await;
            });
            tokio::task::yield_now().await;
            assert!(d.extra_screen(A).is_some());
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
        });
        assert!(!d.extra_taken(B));
        assert!(
            eventually(|| d.extra_screen(A).is_none()),
            "A's session ended"
        );
    }

    #[test]
    fn a_shown_display_that_is_gone_falls_back_to_the_main_one() {
        let fake = Fake::default();
        let plugged = fake.plugged.clone();
        plugged.lock().unwrap().push((SECOND, (1920, 1080)));
        let d = Box::leak(Box::new(Displays::new(
            Box::new(fake),
            Duration::from_secs(60),
        )));
        let (_, a) = d.session_started(A);
        d.switch(A, 1).unwrap();
        drop(a);
        assert!(d.connected(SECOND));
        plugged.lock().unwrap().clear();
        assert!(!d.connected(SECOND));
        let (shown, _a) = d.session_started(A);
        assert!(shown.unwrap().primary);
        assert_eq!(d.chosen(A), None);
    }

    #[test]
    fn size_steps_start_per_kind_and_stay_in_range() {
        let (d, _, _) = displays(Duration::from_secs(60));
        assert_eq!((d.step_wanted(A, true), d.step_wanted(A, false)), (0, 2));
        d.set_step_wanted(A, Some(99));
        assert_eq!(d.step_wanted(A, false), 5);
        assert_eq!(d.step_wanted(B, false), 2, "B's own step");
        d.set_step_wanted(A, None);
        assert_eq!(d.step_wanted(A, false), 2);
    }

    /// After a restart each tablet starts on what it showed last: A on the
    /// second display, B as a sharp extra screen at its size step.
    #[test]
    fn each_tablet_starts_where_it_was_after_a_restart() {
        let dir = temp_dir("restart");
        let file = dir.join("displays.txt");
        let (d, _, _) = displays(Duration::from_secs(60));
        d.remember_in(&file).unwrap();
        let (_, a) = d.session_started(A);
        d.switch(A, 1).unwrap();
        drop(a);
        let (_, b) = d.session_started(B);
        d.set_sharp_wanted(B, true);
        d.set_step_wanted(B, Some(3));
        let index = d.extend(B, wanted((1920, 1088), true), &|| {}).unwrap();
        d.switch(B, index).unwrap();
        d.set_extend_wanted(B, true);
        drop(b);

        let (again, _, _) = displays(Duration::from_secs(60));
        again.remember_in(&file).unwrap();
        let (a, _a) = again.session_started(A);
        assert_eq!(a.map(|s| s.id), Some(SECOND));
        let (b, _b) = again.session_started(B);
        assert!(
            b.unwrap().primary,
            "the extra screen is made again by the host"
        );
        assert!(again.extend_wanted(B) && again.sharp_wanted(B));
        assert_eq!(again.step_wanted(B, true), 3);
        assert!(!again.extend_wanted(A));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// `--display` and `--extend` on the command line win over what the
    /// tablets showed last.
    #[test]
    fn the_command_line_wins_over_the_remembered_display() {
        let dir = temp_dir("command-line");
        let file = dir.join("displays.txt");
        let (d, _, _) = displays(Duration::from_secs(60));
        d.remember_in(&file).unwrap();
        let (_, a) = d.session_started(A);
        d.switch(A, 1).unwrap();
        drop(a);

        let (again, _, _) = displays(Duration::from_secs(60));
        again.remember_in(&file).unwrap();
        again.set_default_display(0).unwrap();
        again.set_default_extend(true);
        assert!(again.extend_by_default());
        let (a, _a) = again.session_started(A);
        assert!(a.unwrap().primary);
        assert!(again.extend_wanted(A));
        assert!(again.set_default_display(9).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// `--sharp` alone sets the kind of extra screen: tablets still start
    /// on the display they showed last.
    #[test]
    fn sharp_alone_keeps_the_remembered_display() {
        let dir = temp_dir("sharp");
        let file = dir.join("displays.txt");
        let (d, _, _) = displays(Duration::from_secs(60));
        d.remember_in(&file).unwrap();
        let (_, a) = d.session_started(A);
        d.switch(A, 1).unwrap();
        d.set_step_wanted(A, Some(4));
        drop(a);

        let (again, _, _) = displays(Duration::from_secs(60));
        again.remember_in(&file).unwrap();
        again.set_default_sharp(true);
        let (a, _a) = again.session_started(A);
        assert_eq!(a.map(|s| s.id), Some(SECOND));
        assert!(again.sharp_wanted(A));
        assert_eq!(again.step_wanted(A, true), 4);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// What the tests of several extra screens look at in the fake OS.
    struct Os {
        made: Arc<AtomicUsize>,
        live: Live,
        slots: Arc<Mutex<Vec<Slot>>>,
        inputs: Inputs,
        hold: Hold,
        hold_drop: Hold,
        renumber: Renumber,
        /// How often a screen was made at a place another one still had.
        twice: Arc<AtomicUsize>,
    }

    /// The display model over a fake OS that can have `screens` virtual
    /// displays at once, for a host that serves as many tablets.
    fn several(screens: usize, grace: Duration, own_input: bool) -> (&'static Displays, Os) {
        let fake = Fake::default();
        fake.screens.store(screens, Ordering::SeqCst);
        fake.own_input.store(own_input, Ordering::SeqCst);
        let os = Os {
            made: fake.made.clone(),
            live: fake.live.clone(),
            slots: fake.slots.clone(),
            inputs: fake.inputs.clone(),
            hold: fake.hold.clone(),
            hold_drop: fake.hold_drop.clone(),
            renumber: fake.renumber.clone(),
            twice: fake.places.twice.clone(),
        };
        let d: &'static Displays = Box::leak(Box::new(Displays::new(Box::new(fake), grace)));
        d.set_session_limit(screens);
        (d, os)
    }

    /// A third tablet.
    const C: Owner = ib_transport::Fingerprint([0xc; 32]);

    /// Makes `owner` an extra screen and shows it; returns its id.
    fn extra_for(d: &Displays, owner: Owner, area: (u32, u32), taken: &dyn Fn()) -> u64 {
        let index = d.extend(owner, wanted(area, false), taken).unwrap();
        d.switch(owner, index).unwrap().id
    }

    /// The extra screens in `owner`'s list.
    fn listed_extras(d: &Displays, owner: Owner) -> Vec<u64> {
        d.for_tablet(owner)
            .into_iter()
            .filter(|x| x.name == EXTRA_NAME)
            .map(|x| x.id)
            .collect()
    }

    /// Counts how often a tablet lost its extra screen.
    fn counter() -> (Arc<AtomicUsize>, impl Fn()) {
        let count = Arc::new(AtomicUsize::new(0));
        let told = count.clone();
        (count, move || {
            told.fetch_add(1, Ordering::SeqCst);
        })
    }

    /// Two tablets are extra screens at once: the OS makes one for each,
    /// at a place of its own, and neither takes the other's.
    #[test]
    fn two_tablets_have_an_extra_screen_each() {
        let (d, os) = several(2, Duration::from_secs(60), false);
        let (_, _a) = d.session_started(A);
        let (_, _b) = d.session_started(B);
        let (told, taken) = counter();
        let a = extra_for(d, A, (1920, 1200), &taken);
        assert!(!d.extra_taken(B), "one is free");
        let index = d.extend(B, wanted((2560, 1600), true), &taken).unwrap();
        let b = d.switch(B, index).unwrap().id;

        assert_ne!(a, b);
        assert_eq!(told.load(Ordering::SeqCst), 0, "nobody lost a screen");
        assert_eq!(os.made.load(Ordering::SeqCst), 2);
        assert_eq!(
            *os.slots.lock().unwrap(),
            [Slot { index: 0, owner: A }, Slot { index: 1, owner: B }]
        );
        assert!(d.still_shows(A, Some(a)) && d.still_shows(B, Some(b)));
        assert!(d.is_extra(a) && d.is_extra(b));
        assert_eq!(d.extra_screen(A).map(|e| e.area), Some((1920, 1200)));
        assert_eq!(d.extra_screen(B).map(|e| e.area), Some((2560, 1600)));
        assert_eq!(
            (listed_extras(d, A), listed_extras(d, B)),
            (vec![a], vec![b])
        );
        assert_eq!(d.all().len(), 3, "the host lists both");
    }

    /// A tablet that stops being an extra screen removes its own only.
    /// Asking again, it gets the free place back.
    #[test]
    fn one_tablet_leaving_its_extra_screen_removes_only_its_own() {
        let (d, os) = several(2, Duration::from_secs(60), false);
        let (_, _a) = d.session_started(A);
        let (_, _b) = d.session_started(B);
        let a = extra_for(d, A, (1920, 1200), &|| {});
        let b = extra_for(d, B, (2560, 1600), &|| {});
        d.stop_extending(B);
        assert_eq!(d.extra_screen(B), None);
        assert!(!d.is_extra(b) && d.still_shows(A, Some(a)));
        assert_eq!(*os.live.lock().unwrap(), vec![(a, (1920, 1200))]);

        extra_for(d, B, (2560, 1600), &|| {});
        assert_eq!(
            os.slots.lock().unwrap().last(),
            Some(&Slot { index: 1, owner: B })
        );
        assert!(d.still_shows(A, Some(a)));
    }

    /// Each tablet's extra screen has its own grace: the tablet that comes
    /// back in time keeps its screen, the other's goes.
    #[test]
    fn each_tablet_has_its_own_grace() {
        let (d, os) = several(2, Duration::from_millis(100), false);
        let (_, a) = d.session_started(A);
        let (_, b) = d.session_started(B);
        let a_id = extra_for(d, A, (1920, 1200), &|| {});
        extra_for(d, B, (2560, 1600), &|| {});
        drop(a);
        drop(b);
        let (_, _a) = d.session_started(A);
        assert!(
            eventually(|| d.extra_screen(B).is_none()),
            "B didn't come back"
        );
        std::thread::sleep(Duration::from_millis(250));
        assert!(d.extra_screen(A).is_some(), "A came back in time");
        assert_eq!(*os.live.lock().unwrap(), vec![(a_id, (1920, 1200))]);
    }

    /// A tablet's new request changes its own screen only: rotated in
    /// place, then another kind made anew at its own place. The other
    /// tablet's screen stays, and nobody is told it lost one.
    #[test]
    fn a_new_request_replaces_only_the_tablets_own_extra_screen() {
        let (d, os) = several(2, Duration::from_secs(60), false);
        let (_, _a) = d.session_started(A);
        let (_, _b) = d.session_started(B);
        let (told, taken) = counter();
        extra_for(d, A, (1920, 1200), &taken);
        let b = extra_for(d, B, (2560, 1600), &taken);
        d.extend(A, wanted((1200, 1920), false), &taken).unwrap();
        assert_eq!(os.made.load(Ordering::SeqCst), 2, "reshaped in place");
        d.extend(A, wanted((1920, 1088), true), &taken).unwrap();
        assert_eq!(os.made.load(Ordering::SeqCst), 3, "a new kind, made anew");
        assert_eq!(
            os.slots.lock().unwrap().last(),
            Some(&Slot { index: 0, owner: A })
        );
        assert_eq!(told.load(Ordering::SeqCst), 0);
        assert!(d.still_shows(B, Some(b)));
        assert_eq!(d.extra_screen(B).map(|e| e.area), Some((2560, 1600)));
        assert_eq!(os.live.lock().unwrap().len(), 2);
    }

    /// A tablet asks again while the OS makes its first screen: its newer
    /// request wins, and the first screen is dropped once made. The other
    /// tablet's screen is not touched.
    #[test]
    fn a_tablets_newer_request_wins_over_its_own_in_flight() {
        let (d, os) = several(2, Duration::from_secs(60), false);
        let (_, _a) = d.session_started(A);
        let (_, _b) = d.session_started(B);
        let b = extra_for(d, B, (2560, 1600), &|| {});
        let (asked_tx, asked) = mpsc::channel();
        let (answer, answer_rx) = mpsc::channel();
        *os.hold.lock().unwrap() = Some((asked_tx, answer_rx));
        let making = std::thread::spawn(move || d.extend(A, wanted((1920, 1200), false), &|| {}));
        asked
            .recv_timeout(Duration::from_secs(5))
            .expect("the OS was not asked for a screen");

        let again = std::thread::spawn(move || extra_for(d, A, (1280, 800), &|| {}));
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(os.slots.lock().unwrap().len(), 2, "the newer waits");
        answer.send(()).unwrap();
        making.join().unwrap().unwrap_err();
        let a = again.join().unwrap();

        assert_eq!(os.twice.load(Ordering::SeqCst), 0);
        assert_eq!(os.made.load(Ordering::SeqCst), 3);
        let mut live = os.live.lock().unwrap().clone();
        live.sort_unstable();
        assert_eq!(live, vec![(b, (2560, 1600)), (a, (1280, 800))]);
        assert_eq!(d.extra_screen(A).map(|e| e.area), Some((1280, 800)));
        assert!(d.still_shows(A, Some(a)) && d.still_shows(B, Some(b)));
    }

    /// Every extra screen is in use: a tablet that asks takes that of a
    /// tablet not in session first, else the one held longest, and the
    /// tablet that had it is told.
    #[test]
    fn with_every_extra_screen_in_use_one_is_taken() {
        let (d, os) = several(2, Duration::from_secs(60), false);
        let (_, _a) = d.session_started(A);
        let (_, b) = d.session_started(B);
        let (_, _c) = d.session_started(C);
        let (told, taken) = counter();
        let a = extra_for(d, A, (1920, 1200), &taken);
        extra_for(d, B, (2560, 1600), &taken);
        assert!(d.extra_taken(C), "both tablets are in session");
        drop(b);
        assert!(!d.extra_taken(C), "B's waits for B only");

        let c = extra_for(d, C, (1280, 800), &taken);
        assert_eq!(told.load(Ordering::SeqCst), 1);
        assert_eq!(d.extra_screen(B), None);
        assert!(!d.extend_wanted(B));
        assert!(d.still_shows(A, Some(a)) && d.still_shows(C, Some(c)));
        assert_eq!(os.made.load(Ordering::SeqCst), 2, "B's, reshaped for C");
        assert_eq!(
            os.slots.lock().unwrap().last(),
            Some(&Slot { index: 1, owner: C })
        );

        // B is back: both others are in session, A's is held longest.
        let (_, _b) = d.session_started(B);
        let b = extra_for(d, B, (2560, 1600), &taken);
        assert_eq!(told.load(Ordering::SeqCst), 2);
        assert_eq!(d.extra_screen(A), None);
        assert!(!d.still_shows(A, Some(a)) && d.still_shows(A, None));
        assert!(d.still_shows(B, Some(b)) && d.still_shows(C, Some(c)));
    }

    /// Every extra screen is in use by tablets in session: a tablet that
    /// asks takes that of the tablet whose pen was used longest ago, not
    /// the screen held longest.
    #[test]
    fn with_every_extra_screen_in_use_the_pen_used_longest_ago_loses_it() {
        let (d, _os) = several(2, Duration::from_secs(60), false);
        d.set_session_limit(3);
        let t0 = std::time::Instant::now();
        let pen_at = |s: Option<u64>| -> LastPenUse {
            Arc::new(move || s.map(|s| t0 + Duration::from_secs(s)))
        };
        let (_, a) = d.session_started(A);
        let (_, b) = d.session_started(B);
        let (_, c) = d.session_started(C);
        // A's screen is held longest, but A's pen was used last.
        a.pen_used_by(pen_at(Some(20)));
        b.pen_used_by(pen_at(Some(10)));
        c.pen_used_by(pen_at(None));
        let (told, taken) = counter();
        let a_screen = extra_for(d, A, (1920, 1200), &taken);
        extra_for(d, B, (2560, 1600), &taken);
        assert!(d.extra_taken(C));

        let c_screen = extra_for(d, C, (1280, 800), &taken);
        assert_eq!(told.load(Ordering::SeqCst), 1);
        assert_eq!(d.extra_screen(B), None, "B's pen was used longest ago");
        assert!(d.still_shows(A, Some(a_screen)) && d.still_shows(C, Some(c_screen)));

        // B draws and asks again: C's pen was never used, so C's goes.
        b.pen_used_by(pen_at(Some(30)));
        extra_for(d, B, (2560, 1600), &taken);
        assert_eq!(told.load(Ordering::SeqCst), 2);
        assert_eq!(d.extra_screen(C), None, "a pen not used yet goes first");
        assert!(d.still_shows(A, Some(a_screen)));
    }

    /// A host that serves one tablet at a time has one extra screen,
    /// however many the OS could make: the newer request takes it.
    #[test]
    fn the_session_limit_caps_the_extra_screens() {
        let (d, os) = several(4, Duration::from_secs(60), false);
        d.set_session_limit(1);
        let (_, _a) = d.session_started(A);
        let (_, _b) = d.session_started(B);
        extra_for(d, A, (1920, 1200), &|| {});
        extra_for(d, B, (2560, 1600), &|| {});
        assert_eq!(os.made.load(Ordering::SeqCst), 1);
        assert_eq!(d.extra_screen(A), None);
        assert!(d.extra_screen(B).is_some());
    }

    /// The host stops while one tablet has an extra screen and the OS
    /// makes another's: both go.
    #[test]
    fn a_host_stop_drops_every_extra_screen_also_one_being_made() {
        let (d, os) = several(2, Duration::from_secs(60), false);
        extra_for(d, A, (1920, 1200), &|| {});
        let (asked_tx, asked) = mpsc::channel();
        let (answer, answer_rx) = mpsc::channel();
        *os.hold.lock().unwrap() = Some((asked_tx, answer_rx));
        let making = std::thread::spawn(move || d.extend(B, wanted((2560, 1600), false), &|| {}));
        asked
            .recv_timeout(Duration::from_secs(5))
            .expect("the OS was not asked for a screen");
        d.stop_all();
        answer.send(()).unwrap();
        making.join().unwrap().unwrap_err();
        assert!(os.live.lock().unwrap().is_empty());
        assert_eq!((d.extra_screen(A), d.extra_screen(B)), (None, None));
        assert_eq!(d.chosen(A), None);
    }

    /// One tablet's extra screen is numbered anew as it is reshaped: that
    /// tablet follows, the other's is not touched.
    #[test]
    fn a_renumbered_extra_screen_is_followed_by_its_own_tablet() {
        let (d, os) = several(2, Duration::from_secs(60), false);
        let a = extra_for(d, A, (1920, 1200), &|| {});
        let b = extra_for(d, B, (2560, 1600), &|| {});
        os.renumber.store(true, Ordering::SeqCst);
        let index = d.extend(A, wanted((1200, 1920), false), &|| {}).unwrap();
        let rotated = d.for_tablet(A)[index].id;
        assert_ne!(rotated, a);
        assert_eq!(d.chosen(A), Some(rotated));
        assert!(d.is_extra(rotated) && !d.is_extra(a) && d.is_extra(b));
        assert!(d.still_shows(B, Some(b)));
    }

    /// Each extra screen's own input (Linux) and place are found by its
    /// id, so the pen reaches the screen its tablet shows.
    #[test]
    fn each_extra_screens_route_is_found_by_its_id() {
        let (d, os) = several(2, Duration::from_secs(60), true);
        let a = extra_for(d, A, (1920, 1200), &|| {});
        let b = extra_for(d, B, (2560, 1600), &|| {});
        assert_eq!(
            (d.extra_index(a), d.extra_index(b), d.extra_index(1)),
            (Some(0), Some(1), None)
        );
        let at = ib_geometry::DesktopPoint { x: 1.0, y: 1.0 };
        let sample = ib_protocol::PenSample::default();
        d.extra_input_sink(b).unwrap().emit(&sample, at).unwrap();
        d.extra_input_sink(a).unwrap().emit(&sample, at).unwrap();
        assert_eq!(*os.inputs.lock().unwrap(), [b, a]);
        assert!(d.extra_input_sink(1).is_none(), "the main display");
    }

    /// GNOME's extra screens are listed apart from the main display (0)
    /// and from each other, place 0 under the id of the one before.
    #[test]
    fn linux_extra_screens_have_ids_of_their_own() {
        let ids: Vec<u64> = (0..ib_inject::uinput_ids::EXTRA_SCREENS)
            .map(linux_extra_id)
            .collect();
        assert_eq!(ids[0], 1);
        assert!(!ids.contains(&0));
        let distinct: HashSet<&u64> = ids.iter().collect();
        assert_eq!(distinct.len(), ids.len());
    }

    /// An extra screen's life handle lasts while the screen does, also
    /// through a reshape, and ends once it is gone, so the Linux pen sink
    /// can free that screen's devices. Another screen's goes on.
    #[test]
    fn an_extra_screens_life_ends_when_it_is_gone() {
        let (d, os) = several(2, Duration::from_secs(60), false);
        let a = extra_for(d, A, (1920, 1200), &|| {});
        let b = extra_for(d, B, (2560, 1600), &|| {});
        let (life_a, life_b) = (d.extra_alive(a).unwrap(), d.extra_alive(b).unwrap());
        assert!(d.extra_alive(1).is_none(), "the main display");
        let index = d.extend(A, wanted((1200, 1920), false), &|| {}).unwrap();
        assert_eq!(d.for_tablet(A)[index].id, a, "reshaped");
        assert!(life_a.upgrade().is_some());
        d.stop_extending(A);
        assert!(life_a.upgrade().is_none());
        assert!(life_b.upgrade().is_some());
        assert_eq!(*os.live.lock().unwrap(), [(b, (2560, 1600))]);
    }

    /// Starts dropping a screen on a thread of its own and holds the drop,
    /// as the OS takes a while to remove a display. Returns once the drop
    /// started, and the sender that lets it finish.
    fn hold_drop(os: &Os, start: impl FnOnce() + Send + 'static) -> mpsc::Sender<()> {
        let (asked_tx, asked) = mpsc::channel();
        let (answer, answer_rx) = mpsc::channel();
        *os.hold_drop.lock().unwrap() = Some((asked_tx, answer_rx));
        std::thread::spawn(start);
        asked
            .recv_timeout(Duration::from_secs(5))
            .expect("the screen was not dropped");
        answer
    }

    /// A's grace runs out and the OS takes its time removing A's screen.
    /// B asks meanwhile for the one screen there is: its screen is made
    /// only once A's is gone, so the OS never has two at one place.
    #[test]
    fn a_screen_at_a_place_whose_last_one_is_still_going_waits_for_it() {
        let (d, os) = several(1, Duration::from_millis(50), false);
        let (_, a) = d.session_started(A);
        let (_, _b) = d.session_started(B);
        extra_for(d, A, (1920, 1200), &|| {});
        let gone = hold_drop(&os, move || drop(a));
        assert_eq!(d.extra_screen(A), None, "out of the model at once");

        let making = std::thread::spawn(move || extra_for(d, B, (2560, 1600), &|| {}));
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(os.slots.lock().unwrap().len(), 1, "B's waits for A's");
        gone.send(()).unwrap();
        let b = making.join().expect("B's screen made once A's was gone");

        assert_eq!(os.twice.load(Ordering::SeqCst), 0);
        assert_eq!(
            os.slots.lock().unwrap().last(),
            Some(&Slot { index: 0, owner: B })
        );
        assert_eq!(*os.live.lock().unwrap(), vec![(b, (2560, 1600))]);
    }

    /// A stops being an extra screen and the OS takes its time removing
    /// it. B, with a free place besides A's, gets that one at once.
    #[test]
    fn a_free_place_whose_last_screen_is_gone_comes_first() {
        let (d, os) = several(2, Duration::from_secs(60), false);
        let (_, _a) = d.session_started(A);
        let (_, _b) = d.session_started(B);
        extra_for(d, A, (1920, 1200), &|| {});
        let gone = hold_drop(&os, move || d.stop_extending(A));

        promptly(move || {
            extra_for(d, B, (2560, 1600), &|| {});
        });
        assert_eq!(
            os.slots.lock().unwrap().last(),
            Some(&Slot { index: 1, owner: B })
        );
        gone.send(()).unwrap();
        assert!(eventually(|| os.live.lock().unwrap().len() == 1));
        assert_eq!(os.twice.load(Ordering::SeqCst), 0);
    }
}

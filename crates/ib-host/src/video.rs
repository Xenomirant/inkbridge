//! Screen streaming pipeline: capture → scale → encode on a dedicated
//! thread, handing encoded chunks to the async sender.
//!
//! The video stream is reliable and ordered, so an encoded delta frame may
//! never be dropped on its own. If the network falls behind (the outgoing
//! queue is full), frames are skipped *before* they are encoded, so the
//! decoder stays in sync and no keyframe is needed; the bitrate is lowered
//! and the newest picture is sent as soon as there is room.

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::thread::JoinHandle;
use std::time::Duration;

use ib_capture::{Frame, FrameData, ScreenSource};
use ib_encode::{
    EncoderConfig, EncoderInfo, InputFormat, VideoEncoder, Want, fit_within, scale_bgra,
};
use ib_protocol::{Region, VideoChunk, VideoCodec};
use tokio::sync::mpsc::error::TrySendError;

use crate::idle::{IDLE_FPS, TabletActivity};
use crate::problems::{HostProblem, ProblemKind, Problems};

/// The software path is CPU-bound: cap its pixel count (≈1080p). A budget
/// rather than per-side limits, so a portrait strip (e.g. 900×1440) keeps
/// its full resolution. The hardware path (M2b) streams at full size.
const SOFTWARE_MAX_PIXELS: u64 = 1920 * 1088;
const FPS: u16 = 60;

/// While two software encoders run (a second tablet's session, with no
/// hardware encoder), the one that started later gets this pixel budget
/// and frame rate instead (ADR-0014, decision 6): two full ones would make
/// both tablets lag. Once it runs alone it goes back to the full ones. The
/// hardware path is not limited.
const SHARED_SOFTWARE_MAX_PIXELS: u64 = 1280 * 720;
const SHARED_SOFTWARE_FPS: u16 = 30;

/// How many times a pipeline tries to start capture of an unavailable
/// screen before it gives up and reports it, [`START_RETRY`] apart (about
/// 1.75 s in all), and for how long at most when each try is slow. The OS
/// may refuse to capture a display for a moment while it reconfigures the
/// desktop (after an extra screen is removed).
const START_TRIES: u32 = 8;
const START_RETRY: Duration = Duration::from_millis(250);
const START_RETRY_FOR: Duration = Duration::from_secs(2);

/// How often a pipeline with a reduced software encoder looks whether it
/// runs alone now.
const SHARE_CHECK: Duration = Duration::from_secs(1);

/// The software encoders running, in the order they started, to tell the
/// later ones.
#[derive(Debug, Default)]
pub struct SoftwareEncoders {
    next: std::sync::atomic::AtomicU64,
    /// The tickets of those running.
    live: std::sync::Mutex<Vec<u64>>,
}

/// The software encoders of this process.
static SOFTWARE_ENCODERS: SoftwareEncoders = SoftwareEncoders {
    next: std::sync::atomic::AtomicU64::new(0),
    live: std::sync::Mutex::new(Vec::new()),
};

impl SoftwareEncoders {
    fn live(&self) -> std::sync::MutexGuard<'_, Vec<u64>> {
        self.live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A place among them while the returned slot lives.
    fn join(&'static self) -> SoftwareSlot {
        let ticket = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.live().push(ticket);
        SoftwareSlot {
            count: self,
            ticket,
        }
    }
}

/// A pipeline's place among the software encoders running. The pipeline
/// keeps it while it encodes in software, also when it rebuilds its
/// encoder for a new region, so it stays the first if it was.
#[derive(Debug)]
struct SoftwareSlot {
    count: &'static SoftwareEncoders,
    ticket: u64,
}

impl SoftwareSlot {
    /// A software encoder that started before this one still runs.
    fn shared(&self) -> bool {
        self.count.live().iter().any(|&t| t < self.ticket)
    }
}

impl Drop for SoftwareSlot {
    fn drop(&mut self) {
        self.count.live().retain(|&t| t != self.ticket);
    }
}

/// Creates a replacement capture source (e.g. CPU capture for the software
/// encoder when the hardware path fails).
pub type SourceFactory = Box<dyn FnOnce() -> Box<dyn ScreenSource> + Send>;

/// Makes the encoder for a frame of a region: [`make_encoder`], or fakes
/// in tests. It is given the backends given up in this process, to leave
/// out, and asked (only for a software encoder) whether it gets the
/// reduced size and rate.
type EncoderFactory = Box<
    dyn FnMut(
            &Frame,
            Region,
            (u32, u32),
            &[&'static str],
            &mut dyn FnMut() -> bool,
        ) -> anyhow::Result<Made>
        + Send,
>;

/// The encode device the user chose (Advanced), `None` for automatic.
static CHOSEN: std::sync::RwLock<Option<String>> = std::sync::RwLock::new(None);

/// Encodes on the device `id` from now on ([`encoders`]), where it can;
/// `None` or `"auto"` chooses automatically. Sessions that start later
/// use it.
pub fn choose_encoder(id: Option<String>) {
    *CHOSEN
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = id.filter(|id| id != "auto");
}

/// The device chosen with [`choose_encoder`].
pub fn chosen_encoder() -> Option<String> {
    CHOSEN
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// An encoder this computer has: a backend on one of its devices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncoderChoice {
    pub backend: &'static str,
    pub device: ib_encode::EncodeDevice,
}

/// Every encoder this computer has, hardware first, for `--list-encoders`
/// and the desktop app's Advanced section.
pub fn encoders() -> Vec<EncoderChoice> {
    ib_encode::backends()
        .into_iter()
        .flat_map(|b| {
            b.devices().into_iter().map(move |device| EncoderChoice {
                backend: b.name(),
                device,
            })
        })
        .collect()
}

/// The `--list-encoders` text.
pub fn describe_encoders() -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for e in encoders() {
        let _ = writeln!(
            out,
            "{:<20} {} ({}, {})",
            e.device.id,
            e.device.name,
            e.backend,
            if e.device.hardware {
                "hardware"
            } else {
                "software"
            }
        );
    }
    out.push_str("auto                 hardware, the capture GPU's first (default)\n");
    out
}

/// The chosen device takes frames in memory (the CPU), so capture should
/// deliver those from the start rather than GPU textures.
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
fn chosen_takes_memory() -> bool {
    let Some(id) = chosen_encoder() else {
        return false;
    };
    ib_encode::backends()
        .iter()
        .filter(|b| b.input() == InputFormat::CpuBgra)
        .any(|b| b.devices().iter().any(|d| d.id == id))
}

/// An encoder [`make_encoder`] made.
struct Made {
    encoder: Box<dyn VideoEncoder>,
    /// It is hardware encoding frames in memory, which the next backend
    /// can take as they are: if it keeps failing, its backend is given up
    /// for the process (see [`GivenUp`]) instead of capture changing.
    gives_way: bool,
    /// Which encoder it is, for the tablet.
    info: EncoderInfo,
}

/// Whether the encoder on device `device` of backend `backend` is the
/// host's intended encoder: the device the user chose (`chosen`;
/// `--encoder`, Advanced), whatever it is, or without a choice `first`,
/// the first candidate (backend, device) before any backend was given up.
fn meant_to_use(
    chosen: Option<&str>,
    first: Option<(&str, &str)>,
    backend: &str,
    device: &str,
) -> bool {
    match chosen {
        Some(id) => id == device,
        None => first == Some((backend, device)),
    }
}

/// Backends given up for the rest of the process because they kept
/// failing to encode (VA-API, so far), with why: later sessions leave them
/// out and say so.
#[derive(Debug, Default)]
struct GivenUp(std::sync::Mutex<Vec<(&'static str, String)>>);

/// Those of this process.
static GIVEN_UP: GivenUp = GivenUp(std::sync::Mutex::new(Vec::new()));

impl GivenUp {
    fn list(&self) -> std::sync::MutexGuard<'_, Vec<(&'static str, String)>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn give_up(&self, backend: &'static str, why: String) {
        let mut list = self.list();
        if list.iter().all(|(b, _)| *b != backend) {
            list.push((backend, why));
        }
    }

    fn names(&self) -> Vec<&'static str> {
        self.list().iter().map(|(b, _)| *b).collect()
    }

    /// Why the first was given up, if one was.
    fn why(&self) -> Option<String> {
        self.list().first().map(|(_, why)| why.clone())
    }
}

#[derive(Debug)]
pub enum VideoCommand {
    SetRegion(Region),
    Keyframe,
    /// Bitrate the tablet asks for (adaptive control), kbit/s.
    Bitrate(u32),
    /// Hold the picture to [`IDLE_FPS`] while this tablet is idle.
    PaceBy(std::sync::Arc<TabletActivity>),
    /// Report the encoder running now, and each different one after it.
    ReportEncoders(tokio::sync::mpsc::UnboundedSender<EncoderInfo>),
    Stop,
}

/// Handle to a running pipeline; stops it when dropped.
#[derive(Debug)]
pub struct VideoPipeline {
    commands: Sender<VideoCommand>,
    thread: Option<JoinHandle<()>>,
}

impl VideoPipeline {
    /// Starts capturing `region` of display `display` (`None`: the main
    /// one), encoding for a client that can show at most `client_max`
    /// pixels, and sending chunks to `out`. What goes wrong meanwhile
    /// (capture, the hardware encoder) is raised in `problems`.
    pub fn start(
        display: Option<u64>,
        region: Region,
        client_max: (u32, u32),
        out: tokio::sync::mpsc::Sender<VideoChunk>,
        problems: &Problems,
    ) -> anyhow::Result<Self> {
        // Windows: GPU capture for the hardware encoder, CPU capture as the
        // fallback if no hardware encoder can be used.
        // A chosen CPU encoder gets CPU frames from the start.
        #[cfg(windows)]
        {
            let gpu = !chosen_takes_memory();
            let fallback = gpu.then(|| {
                Box::new(move || {
                    Box::new(crate::platform::windows_source(false, display))
                        as Box<dyn ScreenSource>
                }) as SourceFactory
            });
            Self::start_with(
                Box::new(crate::platform::windows_source(gpu, display)),
                fallback,
                region,
                client_max,
                out,
                problems,
            )
        }
        // macOS: the system's pixel buffers go to VideoToolbox as they are.
        #[cfg(target_os = "macos")]
        {
            let reporter = problems.clone();
            let gpu = !chosen_takes_memory();
            let fallback: SourceFactory =
                Box::new(move || match crate::platform::mac_source(false, display) {
                    Ok(source) => Box::new(source),
                    Err(e) => {
                        tracing::error!("screen capture: {e}");
                        // The tablet would see a test picture: say why.
                        reporter.capture_failed(&e.into());
                        Box::new(ib_capture::FakeScreenSource::default())
                    }
                });
            Self::start_with(
                Box::new(crate::platform::mac_source(gpu, display)?),
                gpu.then_some(fallback),
                region,
                client_max,
                out,
                problems,
            )
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            Self::start_with(
                crate::platform::capture_source(display)?,
                None,
                region,
                client_max,
                out,
                problems,
            )
        }
    }

    /// Like [`start`](Self::start) with an explicit capture source (tests).
    pub fn start_with(
        source: Box<dyn ScreenSource>,
        fallback: Option<SourceFactory>,
        region: Region,
        client_max: (u32, u32),
        out: tokio::sync::mpsc::Sender<VideoChunk>,
        problems: &Problems,
    ) -> anyhow::Result<Self> {
        Self::start_among(
            source,
            fallback,
            region,
            client_max,
            out,
            problems,
            &SOFTWARE_ENCODERS,
        )
    }

    /// Like [`start_with`](Self::start_with), counting its software
    /// encoder among `software` (tests).
    fn start_among(
        source: Box<dyn ScreenSource>,
        fallback: Option<SourceFactory>,
        region: Region,
        client_max: (u32, u32),
        out: tokio::sync::mpsc::Sender<VideoChunk>,
        problems: &Problems,
        software: &'static SoftwareEncoders,
    ) -> anyhow::Result<Self> {
        let reporter = problems.clone();
        Self::spawn(
            move || {
                Ok(Pipeline {
                    software,
                    ..Pipeline::new(source, fallback, region, client_max, reporter)
                })
            },
            out,
            problems,
        )
    }

    /// Runs the pipeline that `make` builds on the video thread.
    fn spawn(
        make: impl FnOnce() -> anyhow::Result<Pipeline> + Send + 'static,
        out: tokio::sync::mpsc::Sender<VideoChunk>,
        problems: &Problems,
    ) -> anyhow::Result<Self> {
        let (commands, rx) = channel();
        let problems = problems.clone();
        let thread = std::thread::Builder::new()
            .name("inkbridge-video".into())
            .spawn(move || {
                if let Err(e) = make().and_then(|p| run(p, &rx, &out, &problems)) {
                    tracing::error!("video pipeline stopped: {e:#}");
                    problems.capture_failed(&e);
                }
            })?;
        Ok(Self {
            commands,
            thread: Some(thread),
        })
    }

    pub fn set_region(&self, region: Region) {
        let _ = self.commands.send(VideoCommand::SetRegion(region));
    }

    pub fn request_keyframe(&self) {
        let _ = self.commands.send(VideoCommand::Keyframe);
    }

    pub fn set_bitrate(&self, kbps: u32) {
        let _ = self.commands.send(VideoCommand::Bitrate(kbps));
    }

    /// Whether it still runs: `false` once capture couldn't start or the
    /// stream failed (raised as a problem), so the picture is frozen.
    pub fn running(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    /// Holds the picture to [`IDLE_FPS`] while `tablet` is idle
    /// ([`crate::idle`]).
    pub fn pace_by(&self, tablet: std::sync::Arc<TabletActivity>) {
        let _ = self.commands.send(VideoCommand::PaceBy(tablet));
    }

    /// Sends `to` the encoder the picture comes from, as soon as it runs
    /// (at once if one does), and again whenever another one takes over:
    /// the fallback to software, or a rebuild on a different encoder.
    pub fn report_encoders(&self, to: tokio::sync::mpsc::UnboundedSender<EncoderInfo>) {
        let _ = self.commands.send(VideoCommand::ReportEncoders(to));
    }
}

impl Drop for VideoPipeline {
    fn drop(&mut self) {
        let _ = self.commands.send(VideoCommand::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The client's size limit (long side, short side) as (max width, max
/// height) for a picture shaped like `region`.
fn oriented_max(region: Region, client_max: (u32, u32)) -> (u32, u32) {
    let (long, short) = (
        client_max.0.max(client_max.1),
        client_max.0.min(client_max.1),
    );
    if region.width >= region.height {
        (long, short)
    } else {
        (short, long)
    }
}

/// Software encoder settings for the given capture region; `shared`
/// while another software encoder runs (see [`SHARED_SOFTWARE_MAX_PIXELS`]).
fn software_config(region: Region, client_max: (u32, u32), shared: bool) -> EncoderConfig {
    let client_max = oriented_max(region, client_max);
    let (max_pixels, fps) = if shared {
        (SHARED_SOFTWARE_MAX_PIXELS, SHARED_SOFTWARE_FPS)
    } else {
        (SOFTWARE_MAX_PIXELS, FPS)
    };
    let pixels = u64::from(region.width) * u64::from(region.height);
    let budget = if pixels > max_pixels {
        (max_pixels as f64 / pixels as f64).sqrt()
    } else {
        1.0
    };
    let (width, height) = fit_within(
        region.width,
        region.height,
        ((f64::from(region.width) * budget) as u32).min(client_max.0),
        ((f64::from(region.height) * budget) as u32).min(client_max.1),
    );
    // ~6 bits per pixel per second at 60 fps (≈12 Mbit/s at 1080p): generous,
    // because blurry text and strokes are worse than bandwidth on a LAN.
    let bitrate_kbps = (u64::from(width) * u64::from(height) * 6 / 1000) as u32;
    EncoderConfig {
        codec: VideoCodec::H264,
        width,
        height,
        fps,
        bitrate_kbps,
    }
}

/// The size of the picture a tablet gets for a `width × height` area of
/// the desktop, given the largest picture its decoder takes.
pub fn picture_size(width: u32, height: u32, client_max: (u32, u32)) -> (u32, u32) {
    let region = Region {
        x: 0,
        y: 0,
        width,
        height,
    };
    let max = oriented_max(region, client_max);
    fit_within(width, height, max.0, max.1)
}

/// Picture size and bitrate for a hardware encoder: the tablet's full
/// resolution and a generous bitrate for sharp text (≈10 bits/pixel/s,
/// capped for Wi-Fi).
fn hardware_config(region: Region, client_max: (u32, u32)) -> EncoderConfig {
    let (width, height) = picture_size(region.width, region.height, client_max);
    let bitrate_kbps =
        ((u64::from(width) * u64::from(height) * 10 / 1000) as u32).min(HARDWARE_MAX_KBPS);
    EncoderConfig {
        codec: VideoCodec::H264,
        width,
        height,
        fps: FPS,
        bitrate_kbps,
    }
}

/// Builds an encoder for `frame` from this OS's backends, in the order
/// [`ib_encode::candidates`] gives (ADR-0015): hardware at the tablet's
/// full resolution, then software. Backends in `given_up` are left out.
/// `software_shared` is asked only for a software encoder: whether it gets
/// the reduced size and rate (see [`SHARED_SOFTWARE_MAX_PIXELS`]).
fn make_encoder(
    frame: &Frame,
    region: Region,
    client_max: (u32, u32),
    given_up: &[&'static str],
    software_shared: &mut dyn FnMut() -> bool,
) -> anyhow::Result<Made> {
    let backends = ib_encode::backends();
    let input = InputFormat::of(frame);
    let frame_device = ib_encode::frame_device(frame);
    let chosen = chosen_encoder();
    let want = Want {
        codec: VideoCodec::H264,
        input,
        frame_device: frame_device.as_deref(),
        chosen: chosen.as_deref(),
    };
    let first = ib_encode::candidates(&backends, want, |_| false)
        .into_iter()
        .next()
        .map(|c| (c.backend.name(), c.device.id));
    let mut failures = Vec::new();
    for c in ib_encode::candidates(&backends, want, |b| given_up.contains(&b)) {
        let backend = c.backend.name();
        let shared = !c.device.hardware && software_shared();
        let config = if c.device.hardware {
            hardware_config(region, client_max)
        } else {
            software_config(region, client_max, shared)
        };
        match c.backend.open(&c.device, config, frame) {
            Ok(opened) => {
                for skipped in &opened.skipped {
                    tracing::warn!(%skipped, "hardware video encoder skipped");
                }
                tracing::info!(
                    backend,
                    device = %c.device.name,
                    encoder = opened.detail.as_deref().unwrap_or(backend),
                    ?region,
                    width = config.width,
                    height = config.height,
                    fps = config.fps,
                    bitrate_kbps = config.bitrate_kbps,
                    shared,
                    "video encoder"
                );
                // Another encoder on the device failed to set up first
                // (Media Foundation), or this isn't the intended one.
                let first_choice = opened.skipped.is_empty()
                    && meant_to_use(
                        chosen.as_deref(),
                        first.as_ref().map(|(b, d)| (*b, d.as_str())),
                        backend,
                        &c.device.id,
                    );
                return Ok(Made {
                    encoder: opened.encoder,
                    gives_way: c.device.hardware && input == InputFormat::CpuBgra,
                    info: EncoderInfo::new(&c.device, first_choice),
                });
            }
            Err(e) => {
                tracing::debug!(backend, device = %c.device.name, "video encoder unavailable: {e}");
                failures.push(e);
            }
        }
    }
    match failures.len() {
        0 => anyhow::bail!("no video encoder takes {input:?} frames on this computer"),
        1 => Err(failures.remove(0).into()),
        _ => anyhow::bail!(
            "{}",
            failures
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ")
        ),
    }
}

/// The CPU encodes because the hardware encoder was given up, for the
/// reason `why`, earlier in this process: each session says so, not only
/// the one it failed in.
fn note_hardware_given_up(problems: &Problems, why: Option<&str>) {
    if let Some(why) = why {
        problems.raise(HostProblem::software_encoder_until_restart(
            problems.runner(),
            why,
        ));
    }
}

/// Host side of adaptive bitrate: the tablet's request, capped by a local
/// safety limit that drops at once when frames must be skipped (the queue to
/// the network is full) and recovers slowly.
#[derive(Debug)]
struct Rate {
    requested: u32,
    local_cap: u32,
    last_change: std::time::Instant,
    applied: u32,
}

impl Rate {
    const MIN_KBPS: u32 = 1_500;
    const REQUEST_FLOOR_DIVISOR: u32 = 3;

    fn new() -> Self {
        Self {
            requested: u32::MAX,
            local_cap: u32::MAX,
            last_change: std::time::Instant::now(),
            applied: u32::MAX,
        }
    }

    fn on_skip(&mut self, current: u32) {
        self.local_cap = (current.min(self.local_cap) * 4 / 5).max(Self::MIN_KBPS);
        self.last_change = std::time::Instant::now();
    }

    /// Lets the local cap recover by 5% every 2 s without skips.
    fn tick(&mut self) {
        if self.local_cap != u32::MAX && self.last_change.elapsed() >= Duration::from_secs(2) {
            self.local_cap = self.local_cap.saturating_add(self.local_cap / 20);
            self.last_change = std::time::Instant::now();
        }
    }

    /// The bitrate to use for an encoder whose own maximum is `encoder_max`.
    ///
    /// The tablet's request comes from delay measurements, which on a
    /// jittery Wi-Fi fall even when the link has room, so it can lower the
    /// bitrate only to a third of the maximum. Below that the picture gets
    /// worse (or frames are skipped) faster than the latency improves. The
    /// local cap reacts to frames that really could not be sent and has no
    /// such floor.
    fn target(&self, encoder_max: u32) -> u32 {
        self.requested
            .max(encoder_max / Self::REQUEST_FLOOR_DIVISOR)
            .min(self.local_cap)
            .min(encoder_max)
            .max(Self::MIN_KBPS.min(encoder_max))
    }
}

/// The bitrate is lowered at most this often while the network is behind,
/// so one stall doesn't take it straight to the minimum.
const BACKOFF_INTERVAL: Duration = Duration::from_millis(250);

/// Consecutive hardware failures before falling back to software for good.
const HARDWARE_RETRIES: u32 = 3;
/// Stalls in a row ([`ib_encode::EncodeError::Late`]) that count as one
/// failure. A stall skips its frame and asks for a keyframe; an occasional
/// stall (a briefly busy GPU) does not mean the encoder is broken.
const STALL_LIMIT: u32 = 3;
/// Bitrate ceiling for the hardware path (kbit/s).
const HARDWARE_MAX_KBPS: u32 = 25_000;

/// How often a frame is encoded again once the screen stops changing, one
/// every 50 ms. Screen capture delivers nothing for a still screen, so
/// without this the tablet keeps the last frame of the motion, as blurry
/// as the bitrate made it. Costs no latency: nothing else is waiting.
const REFINE_FRAMES: u8 = 4;

fn run(
    mut p: Pipeline,
    commands: &Receiver<VideoCommand>,
    out: &tokio::sync::mpsc::Sender<VideoChunk>,
    problems: &Problems,
) -> anyhow::Result<()> {
    let begun = p.begin(commands);
    // Chosen, or no longer wanted: the tablet doesn't wait for a choice.
    problems.clear(ProblemKind::ChooseScreen);
    if begun? == Flow::Stop {
        return Ok(());
    }
    // The screen is captured: this session's capture problem from an
    // earlier try is solved (another session's stays). So is a missing
    // Screen Recording permission, which is the process's.
    problems.clear(ProblemKind::ScreenCapture);
    problems.clear(ProblemKind::ScreenRecording);
    while p.step(commands, out)? == Flow::Continue {}
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum Flow {
    Continue,
    Stop,
}

/// Where a pipeline reports its encoder (the session tells its tablet).
#[derive(Default)]
struct Told {
    to: Option<tokio::sync::mpsc::UnboundedSender<EncoderInfo>>,
    /// The encoder reported last.
    last: Option<EncoderInfo>,
    /// The pipeline fell back to CPU capture and the software encoder:
    /// encoders from then on are fallbacks.
    fell_back: bool,
}

/// State of one running pipeline (owned by the video thread).
struct Pipeline {
    source: Box<dyn ScreenSource>,
    fallback: Option<SourceFactory>,
    region: Region,
    client_max: (u32, u32),
    /// Makes the encoders ([`make_encoder`] outside tests).
    encoders: EncoderFactory,
    encoder: Option<Made>,
    /// The backends given up in this process ([`GIVEN_UP`] outside tests).
    given_up: &'static GivenUp,
    /// The bitrate the current encoder started with (its maximum).
    encoder_max: u32,
    rate: Rate,
    failures: u32,
    /// Stalls since the last good frame.
    stalls: u32,
    force_key: bool,
    frame_no: u64,
    /// Last captured frame, re-encoded when a keyframe is needed on a static screen.
    last: Option<Frame>,
    /// The encoder skipped the last frame: encode it again when the screen
    /// stays still, so the tablet ends up with the current picture.
    resend: bool,
    /// How many more times to encode the last frame again while the screen
    /// stays still (see [`REFINE_FRAMES`]).
    refine: u8,
    /// When the bitrate was last lowered because the network was behind.
    last_cut: Option<std::time::Instant>,
    /// Where falling back to the software encoder is reported.
    problems: Problems,
    /// The software encoders running, to tell whether this one is a second.
    software: &'static SoftwareEncoders,
    /// Its place among them while it encodes in software.
    software_slot: Option<SoftwareSlot>,
    /// When it last looked whether its reduced software encoder runs alone
    /// now (see [`SHARE_CHECK`]).
    share_checked: std::time::Instant,
    /// When the last frame was encoded (µs of `clock`), to hold an
    /// encoder below [`FPS`], or an idle tablet's picture, to its rate.
    last_encoded: Option<u64>,
    /// Its tablet's pen use, to hold its picture to [`IDLE_FPS`] while
    /// it is idle ([`crate::idle`]).
    idle: Option<std::sync::Arc<TabletActivity>>,
    /// It was idle at the last frame (to log the change).
    was_idle: bool,
    /// The time in µs: [`ib_clock::now_us`], fake in tests.
    clock: Box<dyn Fn() -> u64 + Send>,
    /// Encoder reports for the tablet.
    told: Told,
}

impl Pipeline {
    /// A pipeline for `region`; capture starts with [`begin`](Self::begin).
    fn new(
        source: Box<dyn ScreenSource>,
        fallback: Option<SourceFactory>,
        region: Region,
        client_max: (u32, u32),
        problems: Problems,
    ) -> Self {
        Self {
            source,
            fallback,
            region,
            client_max,
            encoders: Box::new(make_encoder),
            encoder: None,
            given_up: &GIVEN_UP,
            encoder_max: 0,
            rate: Rate::new(),
            failures: 0,
            stalls: 0,
            force_key: true,
            frame_no: 0,
            last: None,
            resend: false,
            refine: 0,
            last_cut: None,
            problems,
            software: &SOFTWARE_ENCODERS,
            software_slot: None,
            share_checked: std::time::Instant::now(),
            last_encoded: None,
            idle: None,
            was_idle: false,
            clock: Box::new(ib_clock::now_us),
            told: Told::default(),
        }
    }

    /// Starts capture. A screen that is unavailable is tried again,
    /// [`START_TRIES`] times in all, [`START_RETRY`] apart, for at most
    /// [`START_RETRY_FOR`]: right after a display change (an extra screen
    /// removed) the OS may refuse to capture a display for a moment. The
    /// commands that arrive meanwhile are followed; [`Flow::Stop`] if one
    /// stops the pipeline. A screen the user hasn't chosen yet (macOS's
    /// picker, ADR-0020) is tried as long as it takes, with the problem
    /// saying what to choose. Other errors are not tried again: waiting
    /// grants no permission, and a start the system failed fails again.
    fn begin(&mut self, commands: &Receiver<VideoCommand>) -> anyhow::Result<Flow> {
        let mut began = std::time::Instant::now();
        let mut tries = 1;
        let mut waited = false;
        loop {
            match start_capture(self.source.as_mut(), self.region, self.client_max) {
                Ok(()) => return Ok(Flow::Continue),
                Err(ib_capture::CaptureError::NotChosen(why)) => {
                    if !waited {
                        tracing::info!("waiting for the screen to be chosen: {why}");
                    }
                    waited = true;
                    self.problems.raise(HostProblem::choose_screen(&why));
                    // The tries for an unavailable screen count from the
                    // choice on.
                    began = std::time::Instant::now();
                    tries = 0;
                }
                Err(e @ ib_capture::CaptureError::Unavailable(_))
                    if tries < START_TRIES && began.elapsed() < START_RETRY_FOR =>
                {
                    tracing::warn!(tries, "screen capture didn't start, trying again: {e}");
                }
                Err(e) => return Err(e.into()),
            }
            tries += 1;
            let until = std::time::Instant::now() + START_RETRY;
            loop {
                let left = until.saturating_duration_since(std::time::Instant::now());
                match commands.recv_timeout(left) {
                    Ok(VideoCommand::SetRegion(r)) => self.region = r,
                    Ok(VideoCommand::Keyframe) => self.force_key = true,
                    Ok(VideoCommand::Bitrate(kbps)) => self.rate.requested = kbps,
                    Ok(VideoCommand::PaceBy(tablet)) => self.idle = Some(tablet),
                    Ok(VideoCommand::ReportEncoders(to)) => {
                        // No encoder yet: the first one is reported once
                        // capture starts and it is made.
                        self.told.to = Some(to);
                        self.told.last = None;
                        self.report_encoder();
                    }
                    Ok(VideoCommand::Stop) | Err(RecvTimeoutError::Disconnected) => {
                        return Ok(Flow::Stop);
                    }
                    Err(RecvTimeoutError::Timeout) => break,
                }
            }
        }
    }

    /// One frame: the commands, the next input, and its encoding.
    fn step(
        &mut self,
        commands: &Receiver<VideoCommand>,
        out: &tokio::sync::mpsc::Sender<VideoChunk>,
    ) -> anyhow::Result<Flow> {
        if self.apply_commands(commands)? == Flow::Stop {
            return Ok(Flow::Stop);
        }
        self.check_alone();
        let Some(frame) = self.next_input()? else {
            return Ok(Flow::Continue);
        };
        if !self.ensure_encoder(&frame)? {
            return Ok(Flow::Continue);
        }
        self.encode_and_send(frame, out)
    }

    /// How long until the encoder may take the next frame: zero, unless it
    /// runs below [`FPS`] (a second software encoder, or its tablet is
    /// idle) and encoded one less than its frame interval ago. Asked
    /// afresh for every frame, so the first frame after the tablet's pen
    /// is used again goes out at once.
    fn too_soon(&mut self) -> Duration {
        let Some(Made { encoder: enc, .. }) = &self.encoder else {
            return Duration::ZERO;
        };
        let encoder_fps = enc.config().fps;
        let now = (self.clock)();
        let idle = self.idle.as_ref().is_some_and(|t| t.idle(now));
        if idle != self.was_idle {
            self.was_idle = idle;
            if idle {
                tracing::info!(
                    fps = IDLE_FPS,
                    "the tablet's pen rests while another is in use"
                );
            } else {
                tracing::info!("full frame rate again");
            }
        }
        let fps = if idle {
            encoder_fps.min(IDLE_FPS)
        } else {
            encoder_fps
        };
        frame_wait(fps, self.last_encoded, now)
    }

    /// About once a [`SHARE_CHECK`]: a software encoder reduced because
    /// another one ran first is rebuilt at the full size and rate once
    /// that one is gone (its tablet left, or it moved to another display).
    fn check_alone(&mut self) {
        if self.share_checked.elapsed() < SHARE_CHECK {
            return;
        }
        self.share_checked = std::time::Instant::now();
        let reduced = self
            .encoder
            .as_ref()
            .is_some_and(|m| m.encoder.config().fps < FPS);
        if reduced && self.software_slot.as_ref().is_some_and(|s| !s.shared()) {
            tracing::info!("the software encoder runs alone now: full size and frame rate");
            self.encoder = None; // rebuilt on the next frame
            self.force_key = true;
        }
    }

    fn apply_commands(&mut self, commands: &Receiver<VideoCommand>) -> anyhow::Result<Flow> {
        loop {
            match commands.try_recv() {
                Ok(VideoCommand::SetRegion(r)) if r != self.region => {
                    self.region = r;
                    start_capture(self.source.as_mut(), r, self.client_max)?;
                    self.encoder = None; // rebuilt for the new size on the next frame
                    self.force_key = true;
                    self.last = None;
                }
                Ok(VideoCommand::SetRegion(_)) => {}
                Ok(VideoCommand::Keyframe) => self.force_key = true,
                Ok(VideoCommand::Bitrate(kbps)) => self.rate.requested = kbps,
                Ok(VideoCommand::PaceBy(tablet)) => self.idle = Some(tablet),
                Ok(VideoCommand::ReportEncoders(to)) => {
                    self.told.to = Some(to);
                    self.told.last = None;
                    self.report_encoder();
                }
                Ok(VideoCommand::Stop) | Err(TryRecvError::Disconnected) => return Ok(Flow::Stop),
                Err(TryRecvError::Empty) => return Ok(Flow::Continue),
            }
        }
    }

    /// The next frame to encode: a fresh capture, or the last one again when
    /// a keyframe is due on a static screen.
    fn next_input(&mut self) -> anyhow::Result<Option<Frame>> {
        // A frame held back by the encoder's rate goes out once its time
        // comes, unless a newer one arrives first.
        let wait = match self.too_soon() {
            soon if self.resend && !soon.is_zero() => soon,
            _ => Duration::from_millis(50),
        };
        Ok(match self.source.next_frame(wait)? {
            Some(f) => {
                self.refine = REFINE_FRAMES;
                Some(f)
            }
            None if self.force_key || self.resend => self.last.clone(),
            None if self.refine > 0 => {
                // The screen stopped changing: the last frame was encoded
                // at whatever quality the motion before it allowed, and no
                // new frame will come to improve it. Encode it again so
                // the still picture gets sharp. Stamped as new, so it
                // doesn't count as a late frame on the tablet.
                self.refine -= 1;
                let now = (self.clock)();
                self.last.clone().map(|mut f| {
                    f.capture_t_us = now;
                    f
                })
            }
            None => None,
        })
    }

    /// Makes sure an encoder exists for `frame`; `false` means "skip this
    /// frame" (e.g. after switching to the software path).
    fn ensure_encoder(&mut self, frame: &Frame) -> anyhow::Result<bool> {
        if self.encoder.is_some() {
            return Ok(true);
        }
        let software = self.software;
        let slot = &mut self.software_slot;
        let mut in_software = false;
        let given_up = self.given_up.names();
        let made = (self.encoders)(frame, self.region, self.client_max, &given_up, &mut || {
            in_software = true;
            slot.get_or_insert_with(|| software.join()).shared()
        });
        if !in_software {
            // Hardware (or none): no place among the software encoders.
            self.software_slot = None;
        }
        match made {
            Ok(mut made) => {
                // After the fallback to CPU capture, the software encoder
                // leads the list, but it is still a fallback.
                made.info.first_choice &= !self.told.fell_back;
                note_hardware_given_up(&self.problems, self.given_up.why().as_deref());
                self.encoder_max = made.encoder.config().bitrate_kbps;
                self.rate.applied = self.encoder_max;
                self.encoder = Some(made);
                self.force_key = true;
                self.report_encoder();
                Ok(true)
            }
            Err(e) => {
                self.fall_back(&e)?;
                Ok(false)
            }
        }
    }

    /// Reports the encoder in use if it differs from the one reported
    /// last (a rebuild of the same encoder is not reported).
    fn report_encoder(&mut self) {
        let (Some(to), Some(made)) = (&self.told.to, &self.encoder) else {
            return;
        };
        let info = made.info.clone();
        if self.told.last.as_ref() != Some(&info) {
            tracing::debug!(encoder = %info.name, software = info.software, "telling the tablet the encoder");
            let _ = to.send(info.clone());
            self.told.last = Some(info);
        }
    }

    /// Switches to CPU capture + software encoding (no usable hardware path).
    fn fall_back(&mut self, why: &anyhow::Error) -> anyhow::Result<()> {
        let make = self
            .fallback
            .take()
            .ok_or_else(|| anyhow::anyhow!("video encoding failed: {why:#}"))?;
        tracing::warn!("hardware video path unavailable ({why:#}); using the software encoder");
        self.problems
            .raise(HostProblem::software_encoder(&format!("{why:#}")));
        self.source = make();
        start_capture(self.source.as_mut(), self.region, self.client_max)?;
        self.told.fell_back = true;
        self.encoder = None;
        self.last = None;
        Ok(())
    }

    /// Keeps `frame` unencoded, to send again when the screen stays still.
    fn skip(&mut self, frame: Frame) -> Flow {
        self.last = Some(frame);
        self.resend = true;
        Flow::Continue
    }

    fn encode_and_send(
        &mut self,
        frame: Frame,
        out: &tokio::sync::mpsc::Sender<VideoChunk>,
    ) -> anyhow::Result<Flow> {
        // Network behind: don't encode a frame that can't be sent. The
        // decoder stays in sync, so the next frame can be a normal one.
        if out.capacity() == 0 {
            if out.is_closed() {
                return Ok(Flow::Stop);
            }
            if self
                .last_cut
                .is_none_or(|t| t.elapsed() >= BACKOFF_INTERVAL)
            {
                self.rate.on_skip(self.rate.applied);
                self.last_cut = Some(std::time::Instant::now());
            }
            return Ok(self.skip(frame));
        }
        // An encoder below the full frame rate takes the newest frame
        // once its interval has passed.
        if !self.too_soon().is_zero() {
            return Ok(self.skip(frame));
        }
        let Made {
            encoder: enc,
            gives_way,
            ..
        } = self.encoder.as_mut().expect("ensure_encoder ran");
        let (backend, gives_way) = (enc.name(), *gives_way);
        self.rate.tick();
        let target = self.rate.target(self.encoder_max);
        if target != self.rate.applied {
            enc.set_bitrate(target);
            self.rate.applied = target;
            tracing::debug!(kbps = target, "video bitrate");
        }
        let cfg = enc.config();
        let input = scale_to(&frame, cfg.width, cfg.height);
        let encoded = match enc.encode(&input, self.force_key) {
            Ok(e) => {
                self.failures = 0;
                self.stalls = 0;
                self.resend = false;
                e
            }
            Err(ib_encode::EncodeError::Dropped) => {
                tracing::trace!("the encoder skipped a frame to hold the bitrate");
                return Ok(self.skip(frame));
            }
            Err(ib_encode::EncodeError::Late) if self.stalls + 1 < STALL_LIMIT => {
                // Skip the frame; the decoder needs a keyframe after it.
                self.stalls += 1;
                tracing::warn!(stalls = self.stalls, "video encode stalled; frame skipped");
                self.force_key = true;
                return Ok(self.skip(frame));
            }
            Err(e) => {
                // Rebuild the encoder; after repeated failures, use software.
                self.stalls = 0;
                self.failures += 1;
                tracing::warn!(failures = self.failures, "video encode failed: {e}");
                self.encoder = None;
                self.force_key = true;
                if self.failures >= HARDWARE_RETRIES {
                    if gives_way {
                        // Same frames, the next backend from now on.
                        tracing::warn!(
                            backend,
                            "the hardware encoder keeps failing; using the next"
                        );
                        let why = e.to_string();
                        note_hardware_given_up(&self.problems, Some(&why));
                        self.given_up.give_up(backend, why);
                        self.failures = 0;
                        return Ok(Flow::Continue);
                    }
                    self.fall_back(&anyhow::Error::new(e))?;
                }
                return Ok(Flow::Continue);
            }
        };
        self.frame_no += 1;
        let done = (self.clock)();
        self.last_encoded = Some(done);
        let chunk = VideoChunk {
            frame_no: self.frame_no,
            kind: encoded.kind,
            width: cfg.width,
            height: cfg.height,
            capture_t_us: encoded.capture_t_us,
            encode_done_t_us: done,
            payload: encoded.data,
        };
        tracing::trace!(
            frame_no = chunk.frame_no,
            kind = ?chunk.kind,
            bytes = chunk.payload.len(),
            "video chunk"
        );
        match out.try_send(chunk) {
            Ok(()) => self.force_key = false,
            // Can't happen after the check above (this thread is the only
            // sender); if it does, the lost frame needs a keyframe after it.
            Err(TrySendError::Full(_)) => {
                self.force_key = true;
                self.rate.on_skip(self.rate.applied);
            }
            Err(TrySendError::Closed(_)) => return Ok(Flow::Stop),
        }
        self.last = Some(frame);
        Ok(Flow::Continue)
    }
}

/// How long until a picture held to `fps` may take the next frame, the
/// last one encoded at `last_us` (µs, as `now_us`): zero at [`FPS`] and
/// above, or once its frame interval has passed.
fn frame_wait(fps: u16, last_us: Option<u64>, now_us: u64) -> Duration {
    if fps == 0 || fps >= FPS {
        return Duration::ZERO;
    }
    let interval_us = 1_000_000 / u64::from(fps);
    last_us.map_or(Duration::ZERO, |t| {
        Duration::from_micros(interval_us.saturating_sub(now_us.saturating_sub(t)))
    })
}

/// Starts capturing `region`. On macOS the system scales the frames to the
/// hardware encoder's size, which is faster than scaling them afterwards.
#[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
fn start_capture(
    source: &mut dyn ScreenSource,
    region: Region,
    client_max: (u32, u32),
) -> Result<(), ib_capture::CaptureError> {
    #[cfg(target_os = "macos")]
    {
        let config = hardware_config(region, client_max);
        source.set_output_size(Some((config.width, config.height)));
    }
    source.start(region)
}

fn scale_to(frame: &Frame, width: u32, height: u32) -> Frame {
    match &frame.data {
        FrameData::Cpu(px) if frame.width != width || frame.height != height => Frame {
            capture_t_us: frame.capture_t_us,
            width,
            height,
            data: FrameData::Cpu(scale_bgra(px, frame.width, frame.height, width, height)),
        },
        _ => frame.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ib_capture::FakeScreenSource;
    use ib_protocol::FrameKind;

    /// A pipeline whose software encoder is the only one: other tests'
    /// pipelines, running at the same time, don't make it a second one.
    fn start_alone(
        source: Box<dyn ScreenSource>,
        fallback: Option<SourceFactory>,
        region: Region,
        client_max: (u32, u32),
        out: tokio::sync::mpsc::Sender<VideoChunk>,
        problems: &Problems,
    ) -> anyhow::Result<VideoPipeline> {
        let alone: &'static SoftwareEncoders = Box::leak(Box::default());
        VideoPipeline::start_among(source, fallback, region, client_max, out, problems, alone)
    }

    fn small() -> Region {
        Region {
            x: 0,
            y: 0,
            width: 64,
            height: 48,
        }
    }

    /// Capture that can't start is a problem in the host's status; a
    /// pipeline that captures again solves it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_screen_that_cant_be_captured_is_reported_until_one_can() {
        let problems = Problems::default();
        let mut status = problems.status().subscribe();
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let p = start_alone(
            Box::new(FakeScreenSource::unavailable("no display connected")),
            None,
            small(),
            (1920, 1080),
            tx,
            &problems,
        )
        .unwrap();
        let reported = tokio::time::timeout(
            Duration::from_secs(5),
            status.wait_for(|s| !s.problems.is_empty()),
        )
        .await
        .expect("the failure is reported")
        .unwrap()
        .problems
        .clone();
        drop(p);
        assert_eq!(reported.len(), 1);
        assert_eq!(reported[0].kind, ProblemKind::ScreenCapture);
        assert!(
            reported[0].summary.contains("no display connected"),
            "{}",
            reported[0].summary
        );

        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let p = start_alone(
            Box::new(FakeScreenSource::default()),
            None,
            small(),
            (1920, 1080),
            tx,
            &problems,
        )
        .unwrap();
        rx.recv().await.expect("frames flow");
        drop(p);
        assert_eq!(problems.status().borrow().problems, []);
    }

    /// Tests of trying capture again while a display change settles.
    mod capture_retry {
        use super::*;
        use ib_capture::CaptureError;
        use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
        use std::sync::{Arc, Mutex};

        /// A screen that counts its starts and keeps the region of the
        /// last one that worked; `refuse`, if set, fails every start.
        struct Counting {
            inner: FakeScreenSource,
            refuse: Option<fn() -> CaptureError>,
            starts: Arc<AtomicU32>,
            started: Arc<Mutex<Option<Region>>>,
        }

        impl ScreenSource for Counting {
            fn name(&self) -> &'static str {
                "counting"
            }
            fn displays(&self) -> Result<Vec<ib_capture::Display>, CaptureError> {
                self.inner.displays()
            }
            fn start(&mut self, region: Region) -> Result<(), CaptureError> {
                self.starts.fetch_add(1, SeqCst);
                if let Some(refuse) = self.refuse {
                    return Err(refuse());
                }
                self.inner.start(region)?;
                *self.started.lock().unwrap() = Some(region);
                Ok(())
            }
            fn next_frame(&mut self, timeout: Duration) -> Result<Option<Frame>, CaptureError> {
                self.inner.next_frame(timeout)
            }
        }

        type Started = Arc<Mutex<Option<Region>>>;

        /// A pipeline on `inner` (or a screen refusing every start with
        /// `refuse`), its start count and the region it started with.
        fn start(
            inner: FakeScreenSource,
            refuse: Option<fn() -> CaptureError>,
            out: tokio::sync::mpsc::Sender<VideoChunk>,
            problems: &Problems,
        ) -> (VideoPipeline, Arc<AtomicU32>, Started) {
            let source = Counting {
                inner,
                refuse,
                starts: Arc::default(),
                started: Arc::default(),
            };
            let (starts, started) = (Arc::clone(&source.starts), Arc::clone(&source.started));
            let p = start_alone(Box::new(source), None, small(), (1920, 1080), out, problems);
            (p.unwrap(), starts, started)
        }

        /// Waits up to 5 s for `done`.
        fn wait(done: impl Fn() -> bool) {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !done() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(done(), "in time");
        }

        /// Capture of a display that the OS is still reconfiguring fails
        /// for a moment: the pipeline tries again, frames flow, and no
        /// problem is raised.
        #[tokio::test(flavor = "multi_thread")]
        async fn capture_that_fails_to_start_a_few_times_is_tried_again() {
            let problems = Problems::default();
            let (tx, mut rx) = tokio::sync::mpsc::channel(8);
            let (p, starts, _) = start(FakeScreenSource::failing_starts(3), None, tx, &problems);
            tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("a picture within the retries")
                .expect("frames flow");
            assert_eq!(starts.load(SeqCst), 4);
            assert!(p.running());
            assert_eq!(problems.status().borrow().problems, []);
        }

        /// A screen not chosen yet in macOS's picker (ADR-0020) is waited
        /// for longer than an unavailable one, with the problem saying what
        /// to choose; once chosen, frames flow and the problem goes.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_screen_not_chosen_yet_is_waited_for() {
            let problems = Problems::default();
            let (tx, mut rx) = tokio::sync::mpsc::channel(8);
            let unchosen = FakeScreenSource::chosen_after(START_TRIES + 2);
            let (p, starts, _) = start(unchosen, None, tx, &problems);
            wait(|| starts.load(SeqCst) > 1);
            assert!(problems.has(ProblemKind::ChooseScreen));
            tokio::time::timeout(Duration::from_secs(10), rx.recv())
                .await
                .expect("a picture once chosen")
                .expect("frames flow");
            assert_eq!(starts.load(SeqCst), START_TRIES + 3);
            assert!(p.running());
            assert_eq!(problems.status().borrow().problems, []);
        }

        /// The tablet stops waiting (it chose another display, or left):
        /// the choice it waited for is no longer asked for.
        #[test]
        fn a_pipeline_stopped_while_waiting_for_a_choice_drops_the_problem() {
            let problems = Problems::default();
            let (tx, _rx) = tokio::sync::mpsc::channel(8);
            let (p, starts, _) = start(FakeScreenSource::chosen_after(1000), None, tx, &problems);
            wait(|| starts.load(SeqCst) > 0 && problems.has(ProblemKind::ChooseScreen));
            drop(p);
            assert_eq!(problems.status().borrow().problems, []);
        }

        /// Capture that never starts is tried up to [`START_TRIES`] times,
        /// then reported within about two seconds; the pipeline has
        /// stopped. A slow machine that oversleeps the waits may reach
        /// [`START_RETRY_FOR`] before the last try, so the count is a range.
        #[test]
        fn capture_that_keeps_failing_is_reported_after_a_bounded_time() {
            let problems = Problems::default();
            let (tx, _rx) = tokio::sync::mpsc::channel(8);
            let began = std::time::Instant::now();
            let unavailable = FakeScreenSource::unavailable("no display connected");
            let (p, starts, _) = start(unavailable, None, tx, &problems);
            wait(|| !p.running());
            let took = began.elapsed();
            assert!(took <= Duration::from_secs(3), "{took:?}");
            let n = starts.load(SeqCst);
            assert!((2..=START_TRIES).contains(&n), "{n} starts");
            assert!(problems.has(ProblemKind::ScreenCapture));
        }

        /// Only an unavailable screen is tried again: waiting grants no
        /// permission, and a start the system failed fails again.
        #[test]
        fn only_an_unavailable_screen_is_tried_again() {
            // On macOS a denied permission is the Screen Recording problem.
            let denied = if cfg!(target_os = "macos") {
                ProblemKind::ScreenRecording
            } else {
                ProblemKind::ScreenCapture
            };
            let errors: [(fn() -> CaptureError, ProblemKind); 2] = [
                (
                    || CaptureError::PermissionDenied("not granted".into()),
                    denied,
                ),
                (
                    || CaptureError::Failed("the system said no".into()),
                    ProblemKind::ScreenCapture,
                ),
            ];
            for (refuse, kind) in errors {
                let problems = Problems::default();
                let (tx, _rx) = tokio::sync::mpsc::channel(8);
                let (p, starts, _) =
                    start(FakeScreenSource::default(), Some(refuse), tx, &problems);
                wait(|| !p.running());
                assert_eq!(starts.load(SeqCst), 1);
                assert!(problems.has(kind));
            }
        }

        /// A pipeline stopped while it waits to try again stops at once,
        /// without raising a problem.
        #[test]
        fn a_pipeline_waiting_to_retry_capture_stops_at_once() {
            let problems = Problems::default();
            let (tx, _rx) = tokio::sync::mpsc::channel(8);
            let unavailable = FakeScreenSource::unavailable("no display connected");
            let (p, starts, _) = start(unavailable, None, tx, &problems);
            wait(|| starts.load(SeqCst) > 0);
            let stopping = std::time::Instant::now();
            drop(p);
            assert!(
                stopping.elapsed() < START_RETRY * 2,
                "{:?}",
                stopping.elapsed()
            );
            assert_eq!(problems.status().borrow().problems, []);
        }

        /// A region set while capture waits to be tried again is the one
        /// it starts with.
        #[test]
        fn a_region_set_while_waiting_to_retry_is_the_one_captured() {
            let (tx, _rx) = tokio::sync::mpsc::channel(8);
            let failing = FakeScreenSource::failing_starts(2);
            let (p, starts, started) = start(failing, None, tx, &Problems::default());
            wait(|| starts.load(SeqCst) > 0);
            let moved = Region {
                x: 8,
                y: 4,
                width: 32,
                height: 24,
            };
            p.set_region(moved);
            wait(|| started.lock().unwrap().is_some());
            assert_eq!(*started.lock().unwrap(), Some(moved));
        }
    }

    /// Falling back from the hardware encoder to the CPU is reported, with
    /// why the hardware path failed.
    #[test]
    fn falling_back_to_the_software_encoder_is_reported() {
        let problems = Problems::default();
        let fallback: SourceFactory = Box::new(|| Box::new(FakeScreenSource::default()));
        let mut p = Pipeline::new(
            Box::new(FakeScreenSource::default()),
            Some(fallback),
            small(),
            (1920, 1080),
            problems.clone(),
        );
        p.fall_back(&anyhow::anyhow!("no H.264 encoder on this GPU"))
            .unwrap();
        let status = problems.status().borrow().clone();
        assert_eq!(status.problems.len(), 1);
        assert_eq!(status.problems[0].kind, ProblemKind::SoftwareEncoder);
        assert!(
            status.problems[0]
                .summary
                .contains("no H.264 encoder on this GPU")
        );
    }

    /// Marks the chunks of the fake hardware and software encoders.
    const HARDWARE: u8 = b'H';
    const SOFTWARE: u8 = b'S';

    /// A fake encoder whose chunks carry `tag` after the start code and
    /// that fails every frame after its first `works_for` (never, without),
    /// and stalls on the calls (counted from 0) `stalls_on` picks.
    struct Flaky {
        inner: ib_encode::FakeEncoder,
        tag: u8,
        works_for: Option<u32>,
        encoded: u32,
        stalls_on: fn(u32) -> bool,
        calls: u32,
    }

    impl Flaky {
        fn boxed(tag: u8, region: Region, works_for: Option<u32>) -> Box<dyn VideoEncoder> {
            Self::stalling(tag, region, works_for, |_| false)
        }

        fn stalling(
            tag: u8,
            region: Region,
            works_for: Option<u32>,
            stalls_on: fn(u32) -> bool,
        ) -> Box<dyn VideoEncoder> {
            Box::new(Self {
                inner: ib_encode::FakeEncoder::new(EncoderConfig {
                    codec: VideoCodec::H264,
                    width: region.width,
                    height: region.height,
                    fps: FPS,
                    bitrate_kbps: 2_000,
                }),
                tag,
                works_for,
                encoded: 0,
                stalls_on,
                calls: 0,
            })
        }
    }

    impl VideoEncoder for Flaky {
        fn name(&self) -> &'static str {
            "flaky"
        }

        fn config(&self) -> EncoderConfig {
            self.inner.config()
        }

        fn encode(
            &mut self,
            frame: &Frame,
            force_keyframe: bool,
        ) -> Result<ib_encode::EncodedFrame, ib_encode::EncodeError> {
            let call = self.calls;
            self.calls += 1;
            if (self.stalls_on)(call) {
                return Err(ib_encode::EncodeError::Late);
            }
            if self.works_for.is_some_and(|n| self.encoded >= n) {
                return Err(ib_encode::EncodeError::Failed("device lost".into()));
            }
            self.encoded += 1;
            let mut out = self.inner.encode(frame, force_keyframe)?;
            out.data.insert(4, self.tag);
            Ok(out)
        }

        fn set_bitrate(&mut self, kbps: u32) {
            self.inner.set_bitrate(kbps);
        }
    }

    /// The [`EncoderInfo`] of the fake encoders of [`start_faked`]:
    /// each is the first of its list (the software one leads the list for
    /// frames in memory), so only the pipeline knows it fell back.
    fn fake_info(tag: u8) -> EncoderInfo {
        let software = tag == SOFTWARE;
        EncoderInfo {
            name: if software { "soft" } else { "hard" }.into(),
            software,
            first_choice: true,
        }
    }

    /// Which fake encoder made `chunk`.
    fn made_by(chunk: &VideoChunk) -> u8 {
        chunk.payload[4]
    }

    /// A running pipeline with faked encoders, and what happened in it.
    struct Faked {
        pipeline: VideoPipeline,
        /// The fallback capture (for the software encoder) was made.
        fell_back: std::sync::Arc<std::sync::atomic::AtomicBool>,
        /// How many hardware encoders were asked for.
        hardware_made: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Faked {
        fn fell_back(&self) -> bool {
            self.fell_back.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn hardware_made(&self) -> usize {
            self.hardware_made.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    /// A pipeline on a host with a hardware encoder, faked: until it falls
    /// back, its encoders come from `hardware` (given how many were asked
    /// for before, and the region); afterwards from a software fake. With
    /// `fallback` off it has no software path (as on Linux).
    fn start_faked(
        hardware: impl FnMut(usize, Region) -> anyhow::Result<Box<dyn VideoEncoder>> + Send + 'static,
        fallback: bool,
        out: tokio::sync::mpsc::Sender<VideoChunk>,
        problems: &Problems,
    ) -> Faked {
        start_faked_gives_way(
            hardware,
            fallback,
            false,
            Box::leak(Box::default()),
            out,
            problems,
        )
    }

    /// Like [`start_faked`], with a hardware encoder that gives way to the
    /// software one if it keeps failing (VA-API on CPU frames), and the
    /// backends given up kept in `given_up`.
    fn start_faked_gives_way(
        mut hardware: impl FnMut(usize, Region) -> anyhow::Result<Box<dyn VideoEncoder>>
        + Send
        + 'static,
        fallback: bool,
        gives_way: bool,
        given_up: &'static GivenUp,
        out: tokio::sync::mpsc::Sender<VideoChunk>,
        problems: &Problems,
    ) -> Faked {
        use std::sync::atomic::Ordering;
        let fell_back = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hardware_made = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (on_fallback, software) = (fell_back.clone(), fell_back.clone());
        let made = hardware_made.clone();
        let fallback: Option<SourceFactory> = fallback.then(|| {
            Box::new(move || {
                on_fallback.store(true, Ordering::SeqCst);
                Box::new(FakeScreenSource::default()) as Box<dyn ScreenSource>
            }) as SourceFactory
        });
        let encoders: EncoderFactory = Box::new(move |_frame, region, _max, given_up, _shared| {
            if software.load(Ordering::SeqCst) || given_up.contains(&"flaky") {
                Ok(Made {
                    encoder: Flaky::boxed(SOFTWARE, region, None),
                    gives_way: false,
                    // The first of the CPU frames' list, as for real.
                    info: fake_info(SOFTWARE),
                })
            } else {
                hardware(made.fetch_add(1, Ordering::SeqCst), region).map(|encoder| Made {
                    encoder,
                    gives_way,
                    info: fake_info(HARDWARE),
                })
            }
        });
        let reporter = problems.clone();
        let pipeline = VideoPipeline::spawn(
            move || {
                let mut p = Pipeline::new(
                    Box::new(FakeScreenSource::default()),
                    fallback,
                    small(),
                    (1920, 1080),
                    reporter,
                );
                p.encoders = encoders;
                p.given_up = given_up;
                Ok(p)
            },
            out,
            problems,
        )
        .unwrap();
        Faked {
            pipeline,
            fell_back,
            hardware_made,
        }
    }

    /// The next `n` chunks.
    async fn next_chunks(
        rx: &mut tokio::sync::mpsc::Receiver<VideoChunk>,
        n: usize,
    ) -> Vec<VideoChunk> {
        let mut chunks = Vec::new();
        while chunks.len() < n {
            let chunk = tokio::time::timeout(Duration::from_secs(10), rx.recv())
                .await
                .expect("no chunk within 10 s")
                .expect("the pipeline stopped");
            chunks.push(chunk);
        }
        chunks
    }

    fn frame_nos(chunks: &[VideoChunk]) -> Vec<u64> {
        chunks.iter().map(|c| c.frame_no).collect()
    }

    /// Asserts that one problem is raised, of `kind`, and that it says `why`.
    fn the_problem(problems: &Problems, kind: ProblemKind, why: &str) {
        let status = problems.status().borrow().clone();
        assert_eq!(status.problems.len(), 1, "{:?}", status.problems);
        assert_eq!(status.problems[0].kind, kind);
        assert!(
            status.problems[0].summary.contains(why),
            "{}",
            status.problems[0].summary
        );
    }

    /// No hardware encoder can be made (no H.264 encoder on this GPU): the
    /// pipeline captures on the CPU and encodes in software from the
    /// start, keyframe first, and says why.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_hardware_encoder_that_cant_be_made_falls_back_to_software() {
        let problems = Problems::default();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let faked = start_faked(
            |_, _| anyhow::bail!("no H.264 encoder on this GPU"),
            true,
            tx,
            &problems,
        );
        let chunks = next_chunks(&mut rx, 4).await;
        assert!(faked.fell_back());
        assert_eq!(faked.hardware_made(), 1, "asked once");
        drop(faked.pipeline);
        assert!(chunks.iter().all(|c| made_by(c) == SOFTWARE));
        assert_eq!(chunks[0].kind, FrameKind::Key);
        assert_eq!(frame_nos(&chunks), [1, 2, 3, 4]);
        the_problem(
            &problems,
            ProblemKind::SoftwareEncoder,
            "no H.264 encoder on this GPU",
        );
    }

    /// A hardware encoder that fails mid-stream is rebuilt; once it has
    /// failed [`HARDWARE_RETRIES`] times in a row the pipeline encodes in
    /// software, and the stream goes on with a keyframe and no gap.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_hardware_encoder_that_keeps_failing_mid_stream_falls_back_to_software() {
        let problems = Problems::default();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        // The first encodes two frames, the rebuilt ones none.
        let faked = start_faked(
            |n, region| {
                Ok(Flaky::boxed(
                    HARDWARE,
                    region,
                    Some(if n == 0 { 2 } else { 0 }),
                ))
            },
            true,
            tx,
            &problems,
        );
        let chunks = next_chunks(&mut rx, 5).await;
        assert!(faked.fell_back());
        assert_eq!(
            faked.hardware_made(),
            HARDWARE_RETRIES as usize,
            "the first one and its rebuilds"
        );
        drop(faked.pipeline);
        let by: Vec<u8> = chunks.iter().map(made_by).collect();
        assert_eq!(by, [HARDWARE, HARDWARE, SOFTWARE, SOFTWARE, SOFTWARE]);
        assert_eq!(frame_nos(&chunks), [1, 2, 3, 4, 5]);
        assert_eq!(
            chunks[2].kind,
            FrameKind::Key,
            "software starts on a keyframe"
        );
        the_problem(&problems, ProblemKind::SoftwareEncoder, "device lost");
    }

    /// A hardware encoder that fails once is rebuilt and goes on with a
    /// keyframe: no fallback, nothing reported.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_hardware_encoder_that_fails_once_is_rebuilt() {
        let problems = Problems::default();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let faked = start_faked(
            |n, region| Ok(Flaky::boxed(HARDWARE, region, (n == 0).then_some(2))),
            true,
            tx,
            &problems,
        );
        let chunks = next_chunks(&mut rx, 5).await;
        assert!(!faked.fell_back());
        assert_eq!(faked.hardware_made(), 2);
        drop(faked.pipeline);
        assert!(chunks.iter().all(|c| made_by(c) == HARDWARE));
        assert_eq!(frame_nos(&chunks), [1, 2, 3, 4, 5]);
        assert_eq!(
            chunks[2].kind,
            FrameKind::Key,
            "the rebuilt one starts on a keyframe"
        );
        assert_eq!(problems.status().borrow().problems, []);
    }

    /// A stall skips its frame and the next one is a keyframe, with the
    /// same encoder: fewer than [`STALL_LIMIT`] stalls in a row, even when
    /// repeated with good frames between, rebuild nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn stalls_skip_a_frame_and_resume_on_a_keyframe() {
        let problems = Problems::default();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let faked = start_faked(
            |_, region| {
                Ok(Flaky::stalling(HARDWARE, region, None, |call| {
                    matches!(call, 2 | 3 | 5 | 6)
                }))
            },
            true,
            tx,
            &problems,
        );
        let chunks = next_chunks(&mut rx, 5).await;
        assert!(!faked.fell_back());
        assert_eq!(faked.hardware_made(), 1, "never rebuilt");
        drop(faked.pipeline);
        let keys: Vec<bool> = chunks.iter().map(|c| c.kind == FrameKind::Key).collect();
        assert_eq!(
            keys,
            [true, false, true, true, false],
            "a keyframe after each stall"
        );
        assert_eq!(frame_nos(&chunks), [1, 2, 3, 4, 5]);
        assert_eq!(problems.status().borrow().problems, []);
    }

    /// [`STALL_LIMIT`] stalls in a row count as one failure: the encoder is
    /// rebuilt and goes on with a keyframe, nothing reported.
    #[tokio::test(flavor = "multi_thread")]
    async fn stalls_in_a_row_rebuild_the_encoder() {
        let problems = Problems::default();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let faked = start_faked(
            |n, region| {
                Ok(if n == 0 {
                    Flaky::stalling(HARDWARE, region, None, |call| call >= 2)
                } else {
                    Flaky::boxed(HARDWARE, region, None)
                })
            },
            true,
            tx,
            &problems,
        );
        let chunks = next_chunks(&mut rx, 4).await;
        assert!(!faked.fell_back());
        assert_eq!(faked.hardware_made(), 2);
        drop(faked.pipeline);
        assert!(chunks.iter().all(|c| made_by(c) == HARDWARE));
        assert_eq!(frame_nos(&chunks), [1, 2, 3, 4]);
        assert_eq!(
            chunks[2].kind,
            FrameKind::Key,
            "the rebuilt one starts on a keyframe"
        );
        assert_eq!(problems.status().borrow().problems, []);
    }

    /// Without a software path to fall back to, an encoder that keeps
    /// failing stops the pipeline (the tablet's stream ends), and the
    /// host's status says why.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_encoder_that_keeps_failing_without_a_fallback_stops_the_stream() {
        let problems = Problems::default();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let faked = start_faked(
            |_, region| Ok(Flaky::boxed(HARDWARE, region, Some(0))),
            false,
            tx,
            &problems,
        );
        let end = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("the pipeline didn't stop");
        assert!(end.is_none(), "no chunk is sent");
        assert_eq!(faked.hardware_made(), HARDWARE_RETRIES as usize);
        drop(faked.pipeline);
        the_problem(&problems, ProblemKind::ScreenCapture, "device lost");
    }

    /// A hardware encoder on frames in memory (VA-API) that keeps failing
    /// is given up for the process: the software encoder takes the same
    /// frames, without changing capture, and so do later sessions, which
    /// say why.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_hardware_encoder_on_memory_frames_that_keeps_failing_gives_way() {
        let problems = Problems::default();
        let given_up: &'static GivenUp = Box::leak(Box::default());
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let faked = start_faked_gives_way(
            |n, region| {
                Ok(Flaky::boxed(
                    HARDWARE,
                    region,
                    Some(if n == 0 { 2 } else { 0 }),
                ))
            },
            false,
            true,
            given_up,
            tx,
            &problems,
        );
        let chunks = next_chunks(&mut rx, 5).await;
        assert!(!faked.fell_back(), "capture is unchanged");
        assert_eq!(faked.hardware_made(), HARDWARE_RETRIES as usize);
        drop(faked.pipeline);
        let by: Vec<u8> = chunks.iter().map(made_by).collect();
        assert_eq!(by, [HARDWARE, HARDWARE, SOFTWARE, SOFTWARE, SOFTWARE]);
        assert_eq!(frame_nos(&chunks), [1, 2, 3, 4, 5]);
        assert_eq!(chunks[2].kind, FrameKind::Key);
        assert_eq!(given_up.names(), ["flaky"]);
        the_problem(&problems, ProblemKind::SoftwareEncoder, "device lost");

        // A later session starts in software and says why.
        let later = Problems::default();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let faked = start_faked_gives_way(
            |_, region| Ok(Flaky::boxed(HARDWARE, region, None)),
            false,
            true,
            given_up,
            tx,
            &later,
        );
        let chunks = next_chunks(&mut rx, 2).await;
        assert_eq!(faked.hardware_made(), 0);
        drop(faked.pipeline);
        assert!(chunks.iter().all(|c| made_by(c) == SOFTWARE));
        the_problem(&later, ProblemKind::SoftwareEncoder, "device lost");
    }

    /// Every machine lists the software encoder, and `--list-encoders`
    /// says what `auto` does; "auto" chooses nothing.
    #[test]
    fn the_encoders_are_listed_and_auto_chooses_none() {
        let all = encoders();
        assert!(
            all.iter()
                .any(|e| e.backend == "openh264" && !e.device.hardware)
        );
        let text = describe_encoders();
        assert!(text.contains("cpu ") && text.contains("auto "), "{text}");
        choose_encoder(Some("auto".into()));
        assert_eq!(chosen_encoder(), None);
    }

    /// The encoders a pipeline reported, waiting a moment for the last.
    async fn reported(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<ib_encode::EncoderInfo>,
    ) -> Vec<(String, bool, bool)> {
        let mut seen = Vec::new();
        while let Ok(Some(info)) = tokio::time::timeout(Duration::from_millis(300), rx.recv()).await
        {
            seen.push((info.name, info.software, info.first_choice));
        }
        seen
    }

    /// The pipeline reports its encoder when the first one starts, and
    /// again when it falls back to software; the rebuilds of the hardware
    /// encoder in between are the same encoder and are not reported.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_encoder_is_reported_at_start_and_on_fallback() {
        let problems = Problems::default();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let faked = start_faked(
            |n, region| {
                Ok(Flaky::boxed(
                    HARDWARE,
                    region,
                    Some(if n == 0 { 2 } else { 0 }),
                ))
            },
            true,
            tx,
            &problems,
        );
        let (info_tx, mut info_rx) = tokio::sync::mpsc::unbounded_channel();
        faked.pipeline.report_encoders(info_tx);
        next_chunks(&mut rx, 5).await;
        assert!(faked.fell_back());
        drop(faked.pipeline);
        assert_eq!(
            reported(&mut info_rx).await,
            [("hard".into(), false, true), ("soft".into(), true, false)]
        );
    }

    /// Asked for its encoder after it started, a pipeline reports the one
    /// running; a rebuild on the same encoder isn't reported again.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_running_encoder_is_reported_once() {
        let problems = Problems::default();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let faked = start_faked(
            |n, region| Ok(Flaky::boxed(HARDWARE, region, (n == 0).then_some(2))),
            true,
            tx,
            &problems,
        );
        next_chunks(&mut rx, 1).await;
        let (info_tx, mut info_rx) = tokio::sync::mpsc::unbounded_channel();
        faked.pipeline.report_encoders(info_tx);
        next_chunks(&mut rx, 4).await;
        assert_eq!(faked.hardware_made(), 2, "rebuilt once");
        drop(faked.pipeline);
        assert_eq!(reported(&mut info_rx).await, [("hard".into(), false, true)]);
    }

    /// The encoder the user chose is the intended one, even the CPU or one
    /// that isn't first; without a choice it is the list's first. Any
    /// other is a fallback, as is the first once given up.
    #[test]
    fn the_chosen_or_first_encoder_is_the_one_meant() {
        let first = Some(("media-foundation", "igpu"));
        assert!(meant_to_use(Some("cpu"), first, "openh264", "cpu"));
        assert!(meant_to_use(
            Some("dgpu"),
            first,
            "media-foundation",
            "dgpu"
        ));
        assert!(!meant_to_use(
            Some("dgpu"),
            first,
            "media-foundation",
            "igpu"
        ));
        assert!(!meant_to_use(Some("dgpu"), first, "openh264", "cpu"));
        assert!(meant_to_use(None, first, "media-foundation", "igpu"));
        assert!(!meant_to_use(None, first, "media-foundation", "dgpu"));
        assert!(!meant_to_use(None, first, "openh264", "cpu"));
        assert!(!meant_to_use(
            None,
            Some(("vaapi", "renderD128")),
            "openh264",
            "cpu"
        ));
    }

    /// A hardware encoder given up for the process (VA-API) is reported in
    /// every session, with a restart as the fix, not only in the one it
    /// failed in.
    #[test]
    fn a_hardware_encoder_given_up_is_reported_in_every_session() {
        let problems = Problems::default();
        note_hardware_given_up(&problems, None);
        assert_eq!(problems.status().borrow().problems, []);
        note_hardware_given_up(&problems, Some("vaEndPicture failed"));
        problems.session_ended();
        assert_eq!(problems.status().borrow().problems, []);
        note_hardware_given_up(&problems, Some("vaEndPicture failed"));
        let status = problems.status().borrow().clone();
        assert_eq!(status.problems.len(), 1);
        assert_eq!(status.problems[0].kind, ProblemKind::SoftwareEncoder);
        assert!(status.problems[0].summary.contains("vaEndPicture failed"));
        assert!(
            status.problems[0]
                .fix
                .contains("start inkbridge-host again"),
            "{}",
            status.problems[0].fix
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn streams_keyframe_first_then_deltas_and_honours_requests() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let region = Region {
            x: 0,
            y: 0,
            width: 128,
            height: 80,
        };
        let p = start_alone(
            Box::new(FakeScreenSource::default()),
            None,
            region,
            (1920, 1080),
            tx,
            &Problems::default(),
        )
        .unwrap();

        let first = rx.recv().await.unwrap();
        assert_eq!(first.kind, FrameKind::Key);
        assert_eq!((first.width, first.height), (128, 80));
        assert!(first.encode_done_t_us >= first.capture_t_us);
        // The fake changes every frame; later frames are deltas until asked.
        let mut saw_delta = false;
        for _ in 0..5 {
            saw_delta |= rx.recv().await.unwrap().kind == FrameKind::Delta;
        }
        assert!(saw_delta);
        p.request_keyframe();
        let mut got_key = false;
        for _ in 0..10 {
            if rx.recv().await.unwrap().kind == FrameKind::Key {
                got_key = true;
                break;
            }
        }
        assert!(got_key, "keyframe request must produce a keyframe");
        drop(p);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_slow_network_skips_frames_before_encoding() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let region = Region {
            x: 0,
            y: 0,
            width: 128,
            height: 80,
        };
        let p = start_alone(
            Box::new(FakeScreenSource::default()),
            None,
            region,
            (1920, 1080),
            tx,
            &Problems::default(),
        )
        .unwrap();
        // Read slowly: the queue is full most of the time.
        let mut chunks = Vec::new();
        for _ in 0..12 {
            tokio::time::sleep(Duration::from_millis(30)).await;
            chunks.push(rx.recv().await.unwrap());
        }
        drop(p);
        assert_eq!(chunks[0].kind, FrameKind::Key);
        // Every encoded frame reaches the tablet: frames are skipped before
        // encoding, so the stream has no gap that would need a keyframe.
        // (The software encoder may still choose a keyframe by itself when
        // the fake screen changes completely.)
        for (i, c) in chunks.iter().enumerate().skip(1) {
            assert_eq!(c.frame_no, chunks[i - 1].frame_no + 1, "chunk {i}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_still_screen_is_refined_a_few_times_then_left_alone() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let region = Region {
            x: 0,
            y: 0,
            width: 128,
            height: 80,
        };
        let p = start_alone(
            Box::new(FakeScreenSource::still_after(3)),
            None,
            region,
            (1920, 1080),
            tx,
            &Problems::default(),
        )
        .unwrap();
        let mut chunks = Vec::new();
        while let Ok(Some(c)) = tokio::time::timeout(Duration::from_millis(600), rx.recv()).await {
            chunks.push(c);
        }
        drop(p);
        assert_eq!(chunks.len(), 3 + usize::from(REFINE_FRAMES));
        // Refinements are ordinary frames with their own (later) time.
        let times: Vec<u64> = chunks.iter().map(|c| c.capture_t_us).collect();
        assert!(times.windows(2).all(|w| w[0] < w[1]), "{times:?}");
        assert!(chunks[3..].iter().all(|c| c.kind != FrameKind::Key));
    }

    #[test]
    fn decoder_limit_applies_to_the_long_and_short_side() {
        let limit = (1920, 1088);
        let region = |width, height| Region {
            x: 0,
            y: 0,
            width,
            height,
        };
        // A portrait strip and the full screen of a 3420x2214 display.
        let portrait = oriented_max(region(1384, 2214), limit);
        assert_eq!(portrait, (1088, 1920));
        assert_eq!(fit_within(1384, 2214, portrait.0, portrait.1), (1088, 1740));
        let landscape = oriented_max(region(3420, 2214), limit);
        assert_eq!(landscape, (1920, 1088));
        assert_eq!(
            fit_within(3420, 2214, landscape.0, landscape.1),
            (1680, 1088)
        );
        // Clients that send one number for both sides are unaffected.
        assert_eq!(oriented_max(region(1384, 2214), (1920, 1920)), (1920, 1920));
    }

    #[test]
    fn rate_follows_tablet_and_backs_off_on_skips() {
        let mut r = Rate::new();
        assert_eq!(r.target(20_000), 20_000); // no request yet: encoder maximum
        r.requested = 8_000;
        assert_eq!(r.target(20_000), 8_000);
        r.requested = 2_000;
        assert_eq!(r.target(20_000), 6_666, "requests stop at a third");
        r.requested = 8_000;
        r.on_skip(8_000);
        assert_eq!(r.target(20_000), 6_400); // immediate local cut
        r.requested = 30_000;
        assert_eq!(r.target(20_000), 6_400, "local cap still applies");
        for _ in 0..10 {
            r.on_skip(Rate::MIN_KBPS);
        }
        assert_eq!(r.target(20_000), Rate::MIN_KBPS);
    }

    #[test]
    fn portrait_strip_keeps_full_resolution_landscape_is_capped() {
        let strip = software_config(
            Region {
                x: 830,
                y: 0,
                width: 900,
                height: 1440,
            },
            (1920, 1920),
            false,
        );
        assert_eq!((strip.width, strip.height), (900, 1440));
        let c = software_config(
            Region {
                x: 0,
                y: 0,
                width: 2560,
                height: 1440,
            },
            (1920, 1920),
            false,
        );
        assert!(u64::from(c.width) * u64::from(c.height) <= SOFTWARE_MAX_PIXELS);
        assert!(
            c.width >= 1900,
            "landscape should stay ~1080p, got {}x{}",
            c.width,
            c.height
        );
    }

    /// A software encoder that starts while another runs (a second
    /// tablet's session) gets a smaller picture and half the frame rate,
    /// until the one that started first is gone.
    #[test]
    fn a_second_software_encoder_gets_a_smaller_picture_and_rate() {
        let screen = Region {
            x: 0,
            y: 0,
            width: 2560,
            height: 1440,
        };
        let full = software_config(screen, (1920, 1920), false);
        let second = software_config(screen, (1920, 1920), true);
        assert_eq!(full.fps, FPS);
        assert_eq!(second.fps, SHARED_SOFTWARE_FPS);
        assert!(u64::from(second.width) * u64::from(second.height) <= SHARED_SOFTWARE_MAX_PIXELS);
        assert!(second.width < full.width && second.bitrate_kbps < full.bitrate_kbps);

        let count: &'static SoftwareEncoders = Box::leak(Box::default());
        let first = count.join();
        let other = count.join();
        assert_eq!((first.shared(), other.shared()), (false, true));
        drop(first);
        assert!(!other.shared(), "alone once the first is gone");
        let third = count.join();
        assert!(third.shared(), "a newer one is the second");
        assert!(!other.shared(), "the older one stays the first");
    }

    /// The first software encoder keeps its place when the tablet zooms or
    /// turns (its encoder is rebuilt for the new region): a tablet that
    /// came later doesn't make it the reduced one.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_first_software_encoder_stays_full_across_a_new_region() {
        let count: &'static SoftwareEncoders = Box::leak(Box::default());
        let screen = Region {
            x: 0,
            y: 0,
            width: 1600,
            height: 900,
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let p = VideoPipeline::start_among(
            Box::new(FakeScreenSource::default()),
            None,
            screen,
            (1920, 1080),
            tx,
            &Problems::default(),
            count,
        )
        .unwrap();
        assert_eq!(rx.recv().await.unwrap().width, screen.width);
        let _later = count.join();
        let zoomed = Region {
            width: 1440,
            ..screen
        };
        p.set_region(zoomed);
        let next = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let c = rx.recv().await.unwrap();
                if c.kind == FrameKind::Key && c.width != screen.width {
                    return c;
                }
            }
        })
        .await
        .expect("no picture of the new region");
        assert_eq!((next.width, next.height), (zoomed.width, zoomed.height));
        drop(p);
    }

    /// A pipeline reduced because another software encoder ran first gets
    /// the full picture (and with it the full frame rate) back once that
    /// one is gone.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reduced_software_encoder_is_full_again_once_alone() {
        let count: &'static SoftwareEncoders = Box::leak(Box::default());
        let first = count.join();
        let screen = Region {
            x: 0,
            y: 0,
            width: 1600,
            height: 900,
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let p = VideoPipeline::start_among(
            Box::new(FakeScreenSource::default()),
            None,
            screen,
            (1920, 1080),
            tx,
            &Problems::default(),
            count,
        )
        .unwrap();
        let reduced = rx.recv().await.unwrap();
        assert_eq!(reduced.kind, FrameKind::Key);
        assert!(
            u64::from(reduced.width) * u64::from(reduced.height) <= SHARED_SOFTWARE_MAX_PIXELS,
            "{}x{}",
            reduced.width,
            reduced.height
        );
        drop(first);
        let full = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let c = rx.recv().await.unwrap();
                if c.width == screen.width {
                    return c;
                }
            }
        })
        .await
        .expect("the encoder was not rebuilt at full size");
        assert_eq!(full.kind, FrameKind::Key);
        assert_eq!(full.height, screen.height);
        // Rebuilt as the only one: the full rate too (see
        // `a_second_software_encoder_gets_a_smaller_picture_and_rate`).
        drop(p);
    }

    /// A screen on fake time: a new frame every [`SCREEN_PERIOD_US`]. It
    /// moves the clock on to the next frame (or by the timeout, if none
    /// comes by then) instead of sleeping.
    struct FakeTimeScreen {
        inner: FakeScreenSource,
        now: std::sync::Arc<std::sync::atomic::AtomicU64>,
        next_us: u64,
    }

    /// A 60 Hz screen.
    const SCREEN_PERIOD_US: u64 = 1_000_000 / 60;

    impl ScreenSource for FakeTimeScreen {
        fn name(&self) -> &'static str {
            "fake time"
        }

        fn displays(&self) -> Result<Vec<ib_capture::Display>, ib_capture::CaptureError> {
            self.inner.displays()
        }

        fn start(&mut self, region: Region) -> Result<(), ib_capture::CaptureError> {
            self.inner.start(region)
        }

        fn next_frame(
            &mut self,
            timeout: Duration,
        ) -> Result<Option<Frame>, ib_capture::CaptureError> {
            use std::sync::atomic::Ordering;
            let now = self.now.load(Ordering::SeqCst);
            let until = now + u64::try_from(timeout.as_micros()).unwrap();
            // A screen delivers its newest frame: older ones are gone.
            while self.next_us + SCREEN_PERIOD_US <= now {
                self.next_us += SCREEN_PERIOD_US;
            }
            if self.next_us > until {
                self.now.store(until, Ordering::SeqCst);
                return Ok(None);
            }
            let at = self.next_us.max(now);
            self.now.store(at, Ordering::SeqCst);
            self.next_us += SCREEN_PERIOD_US;
            Ok(self.inner.next_frame(Duration::ZERO)?.map(|mut f| {
                f.capture_t_us = at;
                f
            }))
        }
    }

    /// A pipeline run step by step on fake time, from a [`FakeTimeScreen`]
    /// through a fake encoder that takes no time.
    struct OnFakeTime {
        pipeline: Pipeline,
        now: std::sync::Arc<std::sync::atomic::AtomicU64>,
        commands: Sender<VideoCommand>,
        commands_rx: Receiver<VideoCommand>,
        out: tokio::sync::mpsc::Sender<VideoChunk>,
        chunks: tokio::sync::mpsc::Receiver<VideoChunk>,
    }

    impl OnFakeTime {
        fn starting_at(start_us: u64) -> Self {
            let now = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(start_us));
            let screen = FakeTimeScreen {
                inner: FakeScreenSource::default(),
                now: std::sync::Arc::clone(&now),
                next_us: start_us,
            };
            let mut pipeline = Pipeline::new(
                Box::new(screen),
                None,
                small(),
                (1920, 1080),
                Problems::default(),
            );
            pipeline.encoders = Box::new(|_frame, region, _max, _given_up, _shared| {
                Ok(Made {
                    encoder: Flaky::boxed(HARDWARE, region, None),
                    gives_way: false,
                    info: fake_info(HARDWARE),
                })
            });
            let clock = std::sync::Arc::clone(&now);
            pipeline.clock = Box::new(move || clock.load(std::sync::atomic::Ordering::SeqCst));
            let (commands, commands_rx) = channel();
            assert_eq!(pipeline.begin(&commands_rx).unwrap(), Flow::Continue);
            let (out, chunks) = tokio::sync::mpsc::channel(4);
            Self {
                pipeline,
                now,
                commands,
                commands_rx,
                out,
                chunks,
            }
        }

        /// Runs until fake time `until_us`, calling `before(now)` before
        /// each step. When the frames it sent were encoded.
        fn run_until(&mut self, until_us: u64, mut before: impl FnMut(u64)) -> Vec<u64> {
            let mut sent = Vec::new();
            loop {
                let now = self.now.load(std::sync::atomic::Ordering::SeqCst);
                if now >= until_us {
                    return sent;
                }
                before(now);
                let flow = self.pipeline.step(&self.commands_rx, &self.out).unwrap();
                assert_eq!(flow, Flow::Continue);
                while let Ok(chunk) = self.chunks.try_recv() {
                    sent.push(chunk.encode_done_t_us);
                }
            }
        }
    }

    /// The gaps between the frames sent from `from_us` to `to_us`.
    fn gaps(sent: &[u64], from_us: u64, to_us: u64) -> Vec<u64> {
        sent.windows(2)
            .filter(|w| w[0] >= from_us && w[1] <= to_us)
            .map(|w| w[1] - w[0])
            .collect()
    }

    const S: u64 = 1_000_000;

    /// While another tablet draws, the picture of a tablet whose pen
    /// rests drops to 30 frames a second once [`crate::idle::IDLE_AFTER`]
    /// has passed, and its first touch or hover brings every frame back
    /// at once (ADR-0014, decision 8). Measured on fake time.
    #[test]
    fn an_idle_tablet_gets_30_fps_until_its_first_touch() {
        use crate::idle::{IDLE_AFTER, PenActivity};
        let start = 10 * S;
        let host = std::sync::Arc::new(PenActivity::default());
        let resting = std::sync::Arc::new(host.join(start));
        let drawing = host.join(start);
        let mut p = OnFakeTime::starting_at(start);
        p.commands
            .send(VideoCommand::PaceBy(std::sync::Arc::clone(&resting)))
            .unwrap();
        let idle_from = start + u64::try_from(IDLE_AFTER.as_micros()).unwrap();
        // Its pen hovers once, at the first step from 5 s on.
        let mut touched = None;
        let sent = p.run_until(start + 6 * S, |now| {
            drawing.used(now);
            if now >= start + 5 * S && touched.is_none() {
                resting.used(now);
                touched = Some(now);
            }
        });
        let touch = touched.unwrap();

        let full = gaps(&sent, start, idle_from - SCREEN_PERIOD_US);
        assert!(full.len() > 150, "{}", full.len());
        assert!(full.iter().all(|&g| g <= SCREEN_PERIOD_US), "{full:?}");

        let interval = S / u64::from(IDLE_FPS);
        let idle = gaps(&sent, idle_from + interval, touch);
        assert!(idle.iter().all(|&g| g >= interval), "{idle:?}");
        let in_a_second = sent
            .iter()
            .filter(|&&t| (touch - S..touch).contains(&t))
            .count();
        assert!(
            (29..=31).contains(&in_a_second),
            "{in_a_second} frames in the last second before the touch"
        );

        let first = sent.iter().find(|&&t| t >= touch).unwrap();
        assert!(
            first - touch <= SCREEN_PERIOD_US,
            "the first frame after the touch came {} µs later",
            first - touch
        );
        let back = gaps(&sent, touch, start + 6 * S);
        assert!(back.len() > 50, "{}", back.len());
        assert!(back.iter().all(|&g| g <= SCREEN_PERIOD_US), "{back:?}");
    }

    /// With one session, a picture is never held back, however long its
    /// tablet's pen rests.
    #[test]
    fn a_single_tablet_always_gets_every_frame() {
        use crate::idle::PenActivity;
        let start = 10 * S;
        let host = std::sync::Arc::new(PenActivity::default());
        let alone = std::sync::Arc::new(host.join(start));
        let mut p = OnFakeTime::starting_at(start);
        p.commands
            .send(VideoCommand::PaceBy(std::sync::Arc::clone(&alone)))
            .unwrap();
        let sent = p.run_until(start + 6 * S, |now| {
            if now < start + S {
                alone.used(now);
            }
        });
        let all = gaps(&sent, start, start + 6 * S);
        assert!(all.len() > 340, "{}", all.len());
        assert!(all.iter().all(|&g| g <= SCREEN_PERIOD_US), "{all:?}");
    }

    /// A second software encoder takes a frame at most every 1/30 s, even
    /// from a screen that changes all the time.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_second_software_encoder_keeps_to_its_frame_rate() {
        let count: &'static SoftwareEncoders = Box::leak(Box::default());
        let _other = count.join();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let p = VideoPipeline::start_among(
            Box::new(FakeScreenSource::default()),
            None,
            small(),
            (1920, 1080),
            tx,
            &Problems::default(),
            count,
        )
        .unwrap();
        let mut done = Vec::new();
        for _ in 0..8 {
            done.push(rx.recv().await.unwrap().encode_done_t_us);
        }
        drop(p);
        let interval = 1_000_000 / u64::from(SHARED_SOFTWARE_FPS);
        for pair in done.windows(2) {
            assert!(
                pair[1] - pair[0] >= interval * 9 / 10,
                "frames {} µs apart",
                pair[1] - pair[0]
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn new_region_changes_the_picture_size() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let p = start_alone(
            Box::new(FakeScreenSource::default()),
            None,
            Region {
                x: 0,
                y: 0,
                width: 128,
                height: 80,
            },
            (1920, 1080),
            tx,
            &Problems::default(),
        )
        .unwrap();
        rx.recv().await.unwrap();
        p.set_region(Region {
            x: 0,
            y: 0,
            width: 64,
            height: 96,
        });
        let mut resized = None;
        for _ in 0..20 {
            let c = rx.recv().await.unwrap();
            if (c.width, c.height) == (64, 96) {
                resized = Some(c);
                break;
            }
        }
        assert_eq!(resized.expect("resized frame").kind, FrameKind::Key);
    }
}

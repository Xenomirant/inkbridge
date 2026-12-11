//! Inkbridge client core for mobile apps (Kotlin now, Swift later).
//!
//! The FFI surface is deliberately small and coarse (ADR-0001):
//! - free functions for identities and pairing codes;
//! - one [`Session`] object: `connect` (blocking; call it off the UI thread),
//!   then non-blocking `send_pen` / `send_transition` from the input thread.
//!
//! The session owns a small Tokio runtime that drives QUIC in the background,
//! so the app never deals with async Rust.

// FFI boundary: UniFFI requires exported functions to take owned values, and
// flat boolean records map most directly onto Kotlin/Swift data classes.
#![allow(clippy::needless_pass_by_value, clippy::struct_excessive_bools)]

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ib_protocol::{
    Buttons, Capabilities, ClientHello, ControlMessage, PROTOCOL_VERSION, PenBatch, PenFeatures,
    PenSample, PenState, Tool, TouchContact, TouchPhase, VideoChunk, VideoCodec,
};
use ib_session::client_handshake;
use ib_transport::{
    ClientEndpoint, Connection, Identity, PairingOffer, PenChannel, TabletListener, UsbmuxListener,
};
use tokio::sync::mpsc;

uniffi::setup_scaffolding!();

mod apple;
mod client;
mod errors;
mod ink;
mod log;
mod pen;
pub use apple::{AvcFrame, Tilt, avc_frame, pencil_tilt};
pub use client::{Attempt, Client, PairedHost};
pub use errors::InkbridgeError;
pub use ink::{InkSegment, InkTrail};
pub use log::{LogLevel, LogSink, set_log_sink};
pub use pen::{Area, PenInput, RawFinger, RawPen, RawTilt};

// ----- Records --------------------------------------------------------------

/// The tablet's long-lived identity; the app stores both blobs privately.
#[derive(Debug, Clone, uniffi::Record)]
pub struct DeviceIdentity {
    pub cert_der: Vec<u8>,
    pub key_der: Vec<u8>,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct PairingInfo {
    pub addresses: Vec<String>,
    pub host_fingerprint: String,
}

/// The tablet's screen and what its video decoder can handle.
#[derive(Debug, Clone, Copy, uniffi::Record)]
pub struct ClientScreen {
    pub width: u32,
    pub height: u32,
    /// Largest picture the H.264 decoder accepts: long and short side in
    /// pixels (either orientation). 0 = unknown.
    pub decode_long: u32,
    pub decode_short: u32,
}

impl ClientScreen {
    /// The largest useful picture as (long side, short side): never more
    /// than the screen shows, never more than the decoder accepts.
    fn max_video(self) -> (u32, u32) {
        let screen = self.width.max(self.height);
        let cap = |limit: u32| {
            if limit == 0 {
                screen
            } else {
                screen.min(limit)
            }
        };
        (cap(self.decode_long), cap(self.decode_short))
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct HostInfo {
    pub name: String,
    pub address: String,
    /// Connected over the USB cable (otherwise Wi-Fi/LAN).
    pub usb: bool,
    pub region_width: u32,
    pub region_height: u32,
    /// Current region's position on the desktop (for the zoomable view).
    pub region_x: i32,
    pub region_y: i32,
    /// The whole display (the zoomable view's bounds).
    pub display_x: i32,
    pub display_y: i32,
    pub display_width: u32,
    pub display_height: u32,
    pub pressure: bool,
    pub tilt: bool,
    pub hover: bool,
    pub eraser: bool,
}

/// One of the computer's displays, for the tablet's display menu.
/// What the computer calls its modifier keys, for the tablet's key row.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct KeyNames {
    /// The Windows key, or Command on a Mac.
    pub meta: String,
    pub ctrl: String,
    pub alt: String,
    pub shift: String,
}

impl Default for KeyNames {
    /// Names for computers that don't say (protocol 0.3 hosts are Windows).
    fn default() -> Self {
        Self {
            meta: "Win".into(),
            ctrl: "Ctrl".into(),
            alt: "Alt".into(),
            shift: "Shift".into(),
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct HostDisplay {
    pub name: String,
    pub width: u32,
    pub height: u32,
    /// The one being shown.
    pub current: bool,
}

/// The computer's displays as last announced, and the one being shown.
#[derive(Debug, Default)]
struct DisplayChoice {
    displays: Vec<ib_protocol::DisplayInfo>,
    current: usize,
}

/// Live latency figures for the on-screen overlay (milliseconds, medians
/// over the last few seconds unless noted).
#[derive(Debug, Clone, Default, uniffi::Record)]
pub struct LatencyReport {
    /// Capture → encoded, on the computer.
    pub encode_ms: f32,
    /// Encoded → received by the tablet (network, one way).
    pub network_ms: f32,
    /// Capture on the computer → shown on the tablet (end to end).
    pub total_ms: f32,
    pub total_p95_ms: f32,
    pub fps: f32,
    /// Clock-sync round trip (lowest recent).
    pub rtt_ms: f32,
    /// Bitrate the tablet currently asks for (adaptive), Mbit/s.
    pub bitrate_mbps: f32,
    /// The computer's video encoder, for the stats line, when it is a
    /// fallback: "software encoder" or "encoder: <name>". `None` for the
    /// intended encoder and with computers before protocol 0.9.
    pub encoder: Option<String>,
}

/// Clock sync and per-stage latency statistics for one session.
#[derive(Debug)]
struct Telemetry {
    rate: ib_clock::BitrateController,
    sync: ib_clock::ClockSync,
    encode: ib_clock::LatencyStats,
    network: ib_clock::LatencyStats,
    total: ib_clock::LatencyStats,
    presented: std::collections::VecDeque<u64>,
    /// What [`LatencyReport::encoder`] says ([`encoder_note`]).
    encoder: Option<String>,
    /// The figures since the last summary in the log.
    period: Period,
}

/// How often the core logs a summary of the picture's latency, while frames
/// are shown: a measurement needs only the tablet's log (`docs/latency.md`).
const SUMMARY_EVERY_US: u64 = 10_000_000;

/// Latency figures over one summary period (all of its frames, not only the
/// overlay's recent window).
#[derive(Debug)]
struct Period {
    /// When it began (tablet clock); `None` before the first frame shown.
    since_us: Option<u64>,
    frames: u32,
    encode: ib_clock::LatencyStats,
    network: ib_clock::LatencyStats,
    total: ib_clock::LatencyStats,
}

impl Default for Period {
    fn default() -> Self {
        // 60 fps for 10 s fits.
        let stats = || ib_clock::LatencyStats::new(1024);
        Self {
            since_us: None,
            frames: 0,
            encode: stats(),
            network: stats(),
            total: stats(),
        }
    }
}

/// A latency summary for the log: medians, the screen's p95 and the frame
/// rate over `seconds`.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Summary {
    seconds: f32,
    fps: f32,
    screen_ms: f32,
    screen_p95_ms: f32,
    encode_ms: f32,
    net_ms: f32,
}

impl Period {
    /// The summary once the period is over at `now_us`, starting the next.
    fn summary_at(&mut self, now_us: u64) -> Option<Summary> {
        let since = *self.since_us.get_or_insert(now_us);
        let elapsed = now_us.saturating_sub(since);
        if elapsed < SUMMARY_EVERY_US {
            return None;
        }
        let ms = |s: &ib_clock::LatencyStats, p: f64| {
            s.percentile_us(p).map_or(0.0, |us| us as f32 / 1000.0)
        };
        let seconds = elapsed as f32 / 1e6;
        let summary = Summary {
            seconds,
            fps: self.frames as f32 / seconds,
            screen_ms: ms(&self.total, 50.0),
            screen_p95_ms: ms(&self.total, 95.0),
            encode_ms: ms(&self.encode, 50.0),
            net_ms: ms(&self.network, 50.0),
        };
        *self = Self {
            since_us: Some(now_us),
            ..Self::default()
        };
        Some(summary)
    }
}

impl Default for Telemetry {
    fn default() -> Self {
        Self {
            rate: ib_clock::BitrateController::new(ib_clock::RateConfig::default()),
            sync: ib_clock::ClockSync::default(),
            encode: ib_clock::LatencyStats::default(),
            network: ib_clock::LatencyStats::default(),
            total: ib_clock::LatencyStats::default(),
            presented: std::collections::VecDeque::new(),
            encoder: None,
            period: Period::default(),
        }
    }
}

impl Telemetry {
    /// Records a received frame; returns a new bitrate target if the
    /// adaptive controller changed it.
    fn on_video(&mut self, chunk: &VideoChunk, received_local_us: u64) -> Option<u32> {
        let encode = chunk.encode_done_t_us.saturating_sub(chunk.capture_t_us);
        self.encode.record_us(encode);
        self.period.encode.record_us(encode);
        let sent = self.sync.remote_to_local(chunk.encode_done_t_us)?;
        let delay = received_local_us.saturating_sub(sent);
        self.network.record_us(delay);
        self.period.network.record_us(delay);
        self.rate.on_delay(received_local_us, delay)
    }

    fn on_presented(&mut self, capture_host_us: u64, now_local_us: u64) {
        if let Some(captured) = self.sync.remote_to_local(capture_host_us) {
            let total = now_local_us.saturating_sub(captured);
            self.total.record_us(total);
            self.period.total.record_us(total);
        }
        self.period.frames += 1;
        if let Some(s) = self.period.summary_at(now_local_us) {
            // Every 10 s at most, never per frame (ADR-0019).
            tracing::info!(
                target: "ib_ffi::latency",
                screen_ms = s.screen_ms,
                screen_p95_ms = s.screen_p95_ms,
                encode_ms = s.encode_ms,
                net_ms = s.net_ms,
                fps = s.fps,
                seconds = s.seconds,
                "picture latency"
            );
        }
        self.presented.push_back(now_local_us);
        while self
            .presented
            .front()
            .is_some_and(|t| now_local_us.saturating_sub(*t) > 1_000_000)
        {
            self.presented.pop_front();
        }
    }

    fn report(&self) -> LatencyReport {
        let ms = |s: &ib_clock::LatencyStats, p: f64| {
            s.percentile_us(p).map_or(0.0, |us| us as f32 / 1000.0)
        };
        LatencyReport {
            encode_ms: ms(&self.encode, 50.0),
            network_ms: ms(&self.network, 50.0),
            total_ms: ms(&self.total, 50.0),
            total_p95_ms: ms(&self.total, 95.0),
            fps: self.presented.len() as f32,
            rtt_ms: self.sync.min_rtt_us().map_or(0.0, |us| us as f32 / 1000.0),
            bitrate_mbps: self.rate.target_kbps() as f32 / 1000.0,
            encoder: self.encoder.clone(),
        }
    }
}

/// The stats line's note on the computer's video encoder (protocol 0.9
/// `Encoder`): `None` for the intended encoder, including a CPU encoder
/// the user chose; otherwise the fallback, which explains a smaller
/// picture or a lower frame rate.
fn encoder_note(name: &str, software: bool, first_choice: bool) -> Option<String> {
    let name = name.trim();
    if first_choice {
        None
    } else if software {
        Some("software encoder".into())
    } else if name.is_empty() {
        Some("another hardware encoder".into())
    } else {
        Some(format!("encoder: {name}"))
    }
}

/// One encoded video frame (Annex-B H.264 access unit).
#[derive(Debug, Clone, uniffi::Record)]
pub struct EncodedVideoFrame {
    pub frame_no: u64,
    pub keyframe: bool,
    pub width: u32,
    pub height: u32,
    pub capture_t_us: u64,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FingerPhase {
    Down,
    Move,
    Up,
    Cancel,
}

/// One finger of a gesture; `x`/`y` normalised to the drawing area.
#[derive(Debug, Clone, Copy, uniffi::Record)]
pub struct Finger {
    pub id: u8,
    pub x: f32,
    pub y: f32,
    pub phase: FingerPhase,
}

impl From<Finger> for TouchContact {
    fn from(f: Finger) -> Self {
        Self {
            id: f.id,
            x: f.x,
            y: f.y,
            phase: match f.phase {
                FingerPhase::Down => TouchPhase::Down,
                FingerPhase::Move => TouchPhase::Move,
                FingerPhase::Up => TouchPhase::Up,
                FingerPhase::Cancel => TouchPhase::Cancel,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum PenContact {
    Hover,
    Contact,
    OutOfRange,
}

/// One stylus sample. `x`/`y` are normalised to the drawing area (0..1).
#[derive(Debug, Clone, Copy, uniffi::Record)]
pub struct StylusSample {
    pub t_us: u64,
    pub x: f32,
    pub y: f32,
    pub pressure: f32,
    pub tilt_x: f32,
    pub tilt_y: f32,
    pub rotation: f32,
    pub contact: PenContact,
    pub eraser: bool,
    pub barrel_button: bool,
}

impl From<StylusSample> for PenSample {
    fn from(s: StylusSample) -> Self {
        let mut buttons = Buttons::default();
        if s.barrel_button {
            buttons = Buttons::BARREL;
        }
        Self {
            t_us: s.t_us,
            x: s.x,
            y: s.y,
            pressure: s.pressure,
            tilt_x: s.tilt_x,
            tilt_y: s.tilt_y,
            rotation: s.rotation,
            state: match s.contact {
                PenContact::Hover => PenState::Hover,
                PenContact::Contact => PenState::Contact,
                PenContact::OutOfRange => PenState::OutOfRange,
            },
            tool: if s.eraser { Tool::Eraser } else { Tool::Pen },
            buttons,
        }
    }
}

// ----- Free functions ---------------------------------------------------------

#[uniffi::export]
pub fn generate_identity() -> Result<DeviceIdentity, InkbridgeError> {
    let id = Identity::generate()
        .map_err(|e| InkbridgeError::storage(format!("no identity for this tablet: {e}")))?;
    Ok(DeviceIdentity {
        cert_der: id.cert_der().to_vec(),
        key_der: id.to_pkcs8_der().to_vec(),
    })
}

#[uniffi::export]
pub fn parse_pairing_code(code: String) -> Result<PairingInfo, InkbridgeError> {
    let offer = PairingOffer::parse(&code).map_err(|e| InkbridgeError::invalid_code(&e))?;
    Ok(PairingInfo {
        addresses: offer.addrs.iter().map(ToString::to_string).collect(),
        host_fingerprint: offer.fingerprint.to_hex(),
    })
}

/// What the home screen says after the tablet `by` took the computer
/// named `computer` over: "iPad is using Studio now." An empty name (a
/// computer may not pass one on) reads "Another tablet".
#[uniffi::export]
pub fn taken_over_notice(by: String, computer: String) -> String {
    match by.trim() {
        "" => format!("Another tablet is using {computer} now."),
        by => format!("{by} is using {computer} now."),
    }
}

/// A tablet's name, or "another tablet" when it has none.
fn tablet_or_another(name: &str) -> &str {
    match name.trim() {
        "" => "another tablet",
        name => name,
    }
}

#[uniffi::export]
pub fn core_version() -> String {
    format!(
        "{} (protocol {PROTOCOL_VERSION})",
        env!("CARGO_PKG_VERSION")
    )
}

// ----- Session -----------------------------------------------------------------

/// A live connection to one computer.
#[derive(uniffi::Object)]
pub struct Session {
    runtime: tokio::runtime::Runtime,
    /// The endpoint, kept for as long as the connection is open (dropping it
    /// would stop QUIC) and dropped once it closes: a cable listener frees
    /// its port then, also while the app still holds this session (an
    /// object of the pad not yet collected). Otherwise the port stays
    /// bound, nothing accepts there, and the computer's next dial on the
    /// cable gets no answer.
    #[cfg_attr(not(test), expect(dead_code, reason = "held, read only by tests"))]
    keep: Arc<Mutex<Option<KeepAlive>>>,
    connection: Connection,
    pen: PenChannel,
    control_tx: mpsc::UnboundedSender<ControlMessage>,
    seq: AtomicU32,
    closed: Arc<AtomicBool>,
    host: HostInfo,
    /// Current desktop region size, updated by the computer.
    region: Arc<Mutex<ib_protocol::Region>>,
    /// Displays to choose from; empty if the computer offers no choice.
    displays: Arc<Mutex<DisplayChoice>>,
    /// Whether the computer types what the tablet sends (protocol 0.3).
    keyboard: Arc<AtomicBool>,
    key_names: Arc<Mutex<KeyNames>>,
    /// Whether fingers go to the computer as plain touch (protocol 0.5
    /// `TouchGestures`).
    native_touch: Arc<AtomicBool>,
    /// Whether the computer's pen is on another tablet (protocol 0.7
    /// `PenElsewhere`).
    pen_elsewhere: Arc<AtomicBool>,
    /// The tablet that took the computer over, ending this session.
    taken_over: Arc<Mutex<Option<String>>>,
    /// Incoming encoded video, if the session streams the screen.
    video: Option<Mutex<mpsc::Receiver<VideoChunk>>>,
    telemetry: Arc<Mutex<Telemetry>>,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("host", &self.host.name)
            .finish_non_exhaustive()
    }
}

#[uniffi::export]
impl Session {
    /// Host details; `region_*` reflect the current mapped desktop area.
    pub fn host(&self) -> HostInfo {
        let mut h = self.host.clone();
        if let Ok(g) = self.region.lock() {
            h.region_x = g.x;
            h.region_y = g.y;
            h.region_width = g.width;
            h.region_height = g.height;
        }
        // After a display change the bounds are those of the new display.
        if let Ok(g) = self.displays.lock()
            && let Some(d) = g.displays.get(g.current)
        {
            h.display_x = d.bounds.x;
            h.display_y = d.bounds.y;
            h.display_width = d.bounds.width;
            h.display_height = d.bounds.height;
        }
        h
    }

    /// The computer's displays, if it has more than one and lets the
    /// tablet choose (otherwise empty).
    pub fn displays(&self) -> Vec<HostDisplay> {
        let Ok(g) = self.displays.lock() else {
            return Vec::new();
        };
        g.displays
            .iter()
            .enumerate()
            .map(|(i, d)| HostDisplay {
                name: d.name.clone(),
                width: d.bounds.width,
                height: d.bounds.height,
                current: i == g.current,
            })
            .collect()
    }

    /// Asks the computer to show and draw on another display (an index
    /// into `displays()`). The change arrives via `displays()` and
    /// `host()`. Never blocks.
    pub fn select_display(&self, index: u32) -> Result<(), InkbridgeError> {
        let index = u8::try_from(index)
            .map_err(|_| InkbridgeError::Transport("There is no such display.".into()))?;
        self.control_tx
            .send(ControlMessage::SelectDisplay { index })
            .map_err(|_| InkbridgeError::ended())
    }

    /// Whether the computer can type for the tablet (show a keyboard).
    pub fn keyboard_available(&self) -> bool {
        self.keyboard.load(Ordering::Acquire)
    }

    /// Whether the computer injects real touch and the tablet shows its
    /// picture (protocol 0.5 `TouchGestures`): fingers can touch it
    /// directly, so the app shows the finger-touch switch. May change
    /// during the session.
    pub fn native_touch(&self) -> bool {
        self.native_touch.load(Ordering::Acquire)
    }

    /// What the computer calls its modifier keys.
    pub fn key_names(&self) -> KeyNames {
        self.key_names.lock().map_or_default(|g| g.clone())
    }

    /// Types `text` on the computer (the tablet keyboard's committed text).
    /// Never blocks; ignored if the computer can't type.
    pub fn type_text(&self, text: String) -> Result<(), InkbridgeError> {
        if !self.keyboard_available() {
            return Ok(());
        }
        for chunk in text_chunks(&text, ib_protocol::MAX_TEXT_LEN) {
            self.control_tx
                .send(ControlMessage::Text(chunk.to_owned()))
                .map_err(|_| InkbridgeError::ended())?;
        }
        Ok(())
    }

    /// Presses a key or shortcut on the computer. Never blocks; ignored if
    /// the computer can't type.
    pub fn press_key(&self, key: TabletKey, modifiers: KeyModifiers) -> Result<(), InkbridgeError> {
        if !self.keyboard_available() {
            return Ok(());
        }
        let Some(key) = key.to_protocol() else {
            return Ok(());
        };
        let mut m = ib_protocol::Modifiers::NONE;
        for (on, bit) in [
            (modifiers.shift, ib_protocol::Modifiers::SHIFT),
            (modifiers.ctrl, ib_protocol::Modifiers::CTRL),
            (modifiers.alt, ib_protocol::Modifiers::ALT),
            (modifiers.meta, ib_protocol::Modifiers::META),
        ] {
            if on {
                m = m.with(bit);
            }
        }
        self.control_tx
            .send(ControlMessage::Key { key, modifiers: m })
            .map_err(|_| InkbridgeError::ended())
    }

    /// Asks the computer to show this part of its display (zoomable view),
    /// in desktop pixels. It adjusts the request (aspect, bounds, minimum
    /// size) and the new region arrives via `host()`. Never blocks.
    pub fn request_view(
        &self,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    ) -> Result<(), InkbridgeError> {
        self.control_tx
            .send(ControlMessage::RequestView(ib_protocol::Region {
                x,
                y,
                width,
                height,
            }))
            .map_err(|_| InkbridgeError::ended())
    }

    /// Reports the drawing area size (after rotation or resizing). The
    /// computer answers with the desktop region it maps there. Never blocks.
    pub fn send_viewport(&self, width: u32, height: u32) -> Result<(), InkbridgeError> {
        self.control_tx
            .send(ControlMessage::Viewport { width, height })
            .map_err(|_| InkbridgeError::ended())
    }

    pub fn is_connected(&self) -> bool {
        !self.closed.load(Ordering::Acquire)
    }

    /// Why the computer ended the session, as a sentence for the pad's
    /// status line, once it has: "Taken over by iPad." when another tablet
    /// took the computer over. `None` while the session runs, and when it
    /// just dropped (`Client::better_session` then reconnects; after a
    /// take-over it doesn't, the user taps the computer to get it back).
    pub fn end_reason(&self) -> Option<String> {
        self.taken_over_by()
            .map(|by| format!("Taken over by {}.", tablet_or_another(&by)))
    }

    /// The name of the tablet that took the computer over, ending this
    /// session (as the computer knows it; may be empty). `None` while the
    /// session runs, and when it just dropped.
    pub fn taken_over_by(&self) -> Option<String> {
        self.taken_over.lock().ok()?.clone()
    }

    /// Whether the computer's one pen is on another tablet (several
    /// tablets in session, protocol 0.7): this tablet's strokes don't
    /// land until its pen takes the pen back, so it draws no local ink
    /// ([`crate::InkTrail`] does that by itself) and may say so. False
    /// with computers before 0.7.
    pub fn pen_elsewhere(&self) -> bool {
        self.pen_elsewhere.load(Ordering::Acquire)
    }

    /// What the home screen says after another tablet took the computer
    /// over: "iPad is using Studio now." ([`taken_over_notice`] with this
    /// computer's name). `None` unless it was taken over.
    pub fn taken_over_notice(&self) -> Option<String> {
        self.taken_over_by()
            .map(|by| taken_over_notice(by, self.host.name.clone()))
    }

    /// Sends samples as unreliable datagrams (split into protocol-sized
    /// batches). Never blocks.
    pub fn send_pen(&self, samples: Vec<StylusSample>) -> Result<(), InkbridgeError> {
        let _guard = self.runtime.enter();
        for chunk in samples.chunks(PenBatch::MAX_SAMPLES) {
            let seq = self.seq.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
            let batch = PenBatch {
                seq,
                samples: chunk.iter().map(|s| PenSample::from(*s)).collect(),
            };
            self.pen.send(&batch).map_err(InkbridgeError::connection)?;
        }
        Ok(())
    }

    /// Sends a contact/tool/button change reliably (in addition to the
    /// datagram), so the computer can never miss a pen-up. Never blocks.
    pub fn send_transition(&self, sample: StylusSample) -> Result<(), InkbridgeError> {
        self.control_tx
            .send(ControlMessage::PenTransition(sample.into()))
            .map_err(|_| InkbridgeError::ended())
    }

    /// Two-finger scroll, touchpad style: centroid (`x`, `y`) and movement
    /// since the last call (`dx`, `dy`), normalised to the drawing area;
    /// `t_us` is the event time; `end` when the fingers lift. The computer
    /// applies acceleration and inertia. Never blocks.
    pub fn send_scroll(
        &self,
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
        t_us: u64,
        end: bool,
    ) -> Result<(), InkbridgeError> {
        self.control_tx
            .send(ControlMessage::Scroll {
                x,
                y,
                dx,
                dy,
                t_us,
                end,
            })
            .map_err(|_| InkbridgeError::ended())
    }

    /// Sends one multi-finger gesture frame (all fingers of the gesture).
    /// The computer injects it as native touch (used for pinch-zoom).
    /// Never blocks.
    pub fn send_touch(&self, fingers: Vec<Finger>) -> Result<(), InkbridgeError> {
        let contacts = fingers
            .into_iter()
            .take(TouchContact::MAX)
            .map(Into::into)
            .collect();
        self.control_tx
            .send(ControlMessage::Touch(contacts))
            .map_err(|_| InkbridgeError::ended())
    }

    /// The computer's certificate fingerprint (hex), as in [`PairedHost`].
    pub fn computer_fingerprint(&self) -> String {
        self.host_fingerprint().to_hex()
    }

    /// Whether the computer streams its screen in this session.
    pub fn has_video(&self) -> bool {
        self.video.is_some()
    }

    /// Next encoded video frame, waiting up to `timeout_ms`. Call from the
    /// decoder thread (blocks); `None` on timeout or end of stream.
    pub fn next_video_frame(&self, timeout_ms: u32) -> Option<EncodedVideoFrame> {
        let video = self.video.as_ref()?;
        let mut rx = video.lock().ok()?;
        let chunk = self.runtime.block_on(async {
            tokio::time::timeout(Duration::from_millis(u64::from(timeout_ms)), rx.recv())
                .await
                .ok()
                .flatten()
        })?;
        Some(EncodedVideoFrame {
            frame_no: chunk.frame_no,
            keyframe: chunk.kind == ib_protocol::FrameKind::Key,
            width: chunk.width,
            height: chunk.height,
            capture_t_us: chunk.capture_t_us,
            data: chunk.payload,
        })
    }

    /// Tells the core a frame captured at `capture_t_us` (computer clock, as
    /// given in the frame) reached the screen, for end-to-end latency.
    pub fn frame_presented(&self, capture_t_us: u64) {
        if let Ok(mut t) = self.telemetry.lock() {
            t.on_presented(capture_t_us, ib_clock::now_us());
        }
    }

    /// Current latency figures for the overlay.
    pub fn latency(&self) -> LatencyReport {
        self.telemetry
            .lock()
            .map_or_else(|_| LatencyReport::default(), |t| t.report())
    }

    /// Asks the computer for a keyframe (decoder start or error). Never blocks.
    pub fn request_keyframe(&self) {
        let _ = self.control_tx.send(ControlMessage::RequestKeyframe);
    }

    /// Smoothed network round-trip time in microseconds.
    pub fn rtt_us(&self) -> u64 {
        u64::try_from(self.connection.rtt().as_micros()).unwrap_or(u64::MAX)
    }

    /// Ends the session politely. (Named `disconnect` because UniFFI
    /// objects already have `close()`, which frees the native object.)
    ///
    /// Blocks for up to ~0.3 s while the goodbye is delivered, so the
    /// computer releases the pen at once instead of after its idle timeout.
    /// Call off the UI thread.
    pub fn disconnect(&self) {
        let _ = self.control_tx.send(ControlMessage::Goodbye);
        let closed = self.closed.clone();
        let conn = self.connection.clone();
        self.runtime.block_on(async move {
            // The control task sets `closed` once the goodbye is flushed.
            let deadline = tokio::time::Instant::now() + Duration::from_millis(300);
            while !closed.load(Ordering::Acquire) && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            conn.close("tablet closed the session");
        });
    }
}

/// The computer over the network: `adb reverse` on loopback first (TCP),
/// then each address of the pairing code, QUIC with TCP as fallback.
pub(crate) async fn dial_network(
    offer: &PairingOffer,
    identity: Identity,
    adb_reverse: Option<std::net::SocketAddr>,
) -> Result<(KeepAlive, Connection), InkbridgeError> {
    let endpoint = ClientEndpoint::new(identity).map_err(InkbridgeError::connection)?;
    let mut tried = Vec::new();
    // A USB cable with `adb reverse` (the host's --adb option) brings the
    // computer to `adb_reverse`, this tablet's own loopback, over TCP only.
    // Nothing listening there is refused at once.
    if let Some(adb) = adb_reverse
        && let Ok(Ok(c)) = tokio::time::timeout(
            Duration::from_secs(2),
            endpoint.connect_tcp(adb, offer.fingerprint),
        )
        .await
    {
        return Ok((KeepAlive::Client(endpoint), c));
    }
    for addr in &offer.addrs {
        // QUIC, or TCP where UDP doesn't get through.
        let attempt = endpoint.connect_any(*addr, offer.fingerprint);
        if let Ok(Ok(c)) = tokio::time::timeout(Duration::from_secs(3), attempt).await {
            return Ok((KeepAlive::Client(endpoint), c));
        }
        tried.push(*addr);
    }
    Err(InkbridgeError::unreachable(&tried))
}

/// Interface name prefixes that aren't the local network: USB tethering
/// (the cable's own link), VPNs and tunnels, mobile data.
const NOT_LOCAL_NETWORK: [&str; 11] = [
    "rndis", "usb", "ncm", "tun", "ppp", "wg", "utun", "ipsec", "rmnet", "ccmni", "pdp_ip",
];

/// This tablet's IPv4 addresses on the local network, Wi-Fi first: of
/// `interfaces` (name, address), without loopback, link-local addresses,
/// the cable's link, tunnels and mobile data.
fn local_network(
    interfaces: impl IntoIterator<Item = (String, std::net::Ipv4Addr)>,
) -> Vec<std::net::Ipv4Addr> {
    let mut found: Vec<(bool, std::net::Ipv4Addr)> = Vec::new();
    for (name, ip) in interfaces {
        let elsewhere = NOT_LOCAL_NETWORK.iter().any(|p| name.starts_with(p));
        if ip.is_loopback()
            || ip.is_link_local()
            || elsewhere
            || found.iter().any(|(_, s)| *s == ip)
        {
            continue;
        }
        let wifi = name.starts_with("wlan") || name.starts_with("en");
        found.push((!wifi, ip));
    }
    found.sort_by_key(|(not_wifi, _)| *not_wifi);
    found.into_iter().map(|(_, ip)| ip).collect()
}

fn local_network_now() -> Vec<std::net::Ipv4Addr> {
    let interfaces = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|i| match i.ip() {
            std::net::IpAddr::V4(ip) => Some((i.name, ip)),
            std::net::IpAddr::V6(_) => None,
        });
    local_network(interfaces)
}

/// Where this tablet listens while it connects ([`listen_network`]), for
/// the computer to remember (`ControlMessage::Addresses`).
fn listening_addresses() -> Vec<std::net::SocketAddr> {
    local_network_now()
        .into_iter()
        .take(ib_protocol::MAX_ADDRESSES)
        .map(|ip| std::net::SocketAddr::from((ip, ib_protocol::TABLET_PORT)))
        .collect()
}

/// After how long a connection the user asked for shows the tablet code
/// (ADR-0017): the tablet's own connection usually completes well before.
pub(crate) const CODE_AFTER: Duration = Duration::from_secs(3);

/// How long the tablet waits for the computer once the code shows: time
/// to read it and type it on the computer.
pub(crate) const CODE_WAIT: Duration = Duration::from_secs(180);

/// The network the other way round (ADR-0017): waits up to `wait` for the
/// computer `host` to dial this tablet on the local network, at an address
/// it remembers. With `code` (the user asked for this connection), the
/// tablet code shows there after [`CODE_AFTER`], and the wait lasts
/// [`CODE_WAIT`]: a computer this tablet can't reach dials it once its
/// user types the code.
pub(crate) async fn listen_network(
    identity: &Identity,
    host: ib_transport::Fingerprint,
    wait: Duration,
    code: Option<&crate::client::Attempt>,
) -> Result<(KeepAlive, Connection), InkbridgeError> {
    let started = tokio::time::Instant::now();
    let any = std::net::Ipv4Addr::UNSPECIFIED;
    let listener = TabletListener::bind(identity, (any, ib_protocol::TABLET_PORT).into(), [host])
        .or_else(|_| TabletListener::bind(identity, (any, 0).into(), [host]))
        .map_err(InkbridgeError::connection)?
        // Bound to every interface, it takes the computer only on the local
        // network: not on mobile data or a VPN (ADR-0017, security).
        .only_at(|ip| match ip {
            std::net::IpAddr::V4(v4) => local_network_now().contains(&v4),
            std::net::IpAddr::V6(_) => false,
        });
    let port = listener
        .local_addr()
        .map_err(InkbridgeError::connection)?
        .port();
    let mut deadline = started + wait;
    // `None`: the wait is over.
    let accepted = {
        let accept = listener.accept();
        tokio::pin!(accept);
        let show = tokio::time::sleep_until(started + CODE_AFTER);
        tokio::pin!(show);
        let mut shown = code.is_none();
        loop {
            tokio::select! {
                accepted = &mut accept => break Some(accepted),
                () = &mut show, if !shown => {
                    shown = true;
                    if let (Some(attempt), Some(ip)) = (code, local_network_now().first()) {
                        let addr = std::net::SocketAddrV4::new(*ip, port);
                        attempt.show_code(ib_protocol::tablet_code::encode(addr));
                        deadline = started + CODE_WAIT;
                    }
                },
                () = tokio::time::sleep_until(deadline) => break None,
            }
        }
    };
    match accepted {
        Some(Some(Ok(c))) => {
            // Kept for the session (the connection shares its socket), it
            // takes nobody else in.
            listener.stop_accepting();
            Ok((KeepAlive::Usb(listener), c))
        }
        Some(Some(Err(e))) => Err(InkbridgeError::connection(e)),
        Some(None) | None => Err(InkbridgeError::no_cable()),
    }
}

/// USB tethering (Android): waits up to `wait` for the computer to dial
/// in on the tablet's address on the tethering link.
pub(crate) async fn listen_tether(
    identity: &Identity,
    ip: std::net::IpAddr,
    hosts: &[ib_transport::Fingerprint],
    wait: Duration,
) -> Result<(KeepAlive, Connection), InkbridgeError> {
    let addr = std::net::SocketAddr::new(ip, ib_protocol::DEFAULT_PORT);
    let deadline = tokio::time::Instant::now() + wait;
    let listener = bind_by(
        || TabletListener::bind(identity, addr, hosts.iter().copied()),
        deadline,
    )
    .await?;
    match tokio::time::timeout_at(deadline, listener.accept()).await {
        Ok(Some(Ok(c))) => Ok((KeepAlive::Usb(listener), c)),
        Ok(Some(Err(e))) => Err(InkbridgeError::connection(e)),
        Ok(None) | Err(_) => Err(InkbridgeError::no_cable()),
    }
}

/// USB through `usbmuxd` (iPad): waits up to `wait` for one of the
/// computers `hosts` to dial loopback port 27840, where `usbmuxd` delivers
/// its connections.
pub(crate) async fn listen_usbmux(
    identity: &Identity,
    hosts: &[ib_transport::Fingerprint],
    wait: Duration,
) -> Result<(KeepAlive, Connection), InkbridgeError> {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], ib_protocol::DEFAULT_PORT));
    let deadline = tokio::time::Instant::now() + wait;
    let listener = bind_by(
        || UsbmuxListener::bind(identity, addr, hosts.iter().copied()),
        deadline,
    )
    .await
    .inspect_err(|e| tracing::debug!("the cable's port stayed taken: {e}"))?;
    match tokio::time::timeout_at(deadline, listener.accept()).await {
        Ok(Ok(c)) => Ok((KeepAlive::Usbmux(listener), c)),
        Ok(Err(e)) => {
            tracing::debug!("a session on the cable failed: {e}");
            Err(InkbridgeError::connection(e))
        }
        Err(_) => Err(InkbridgeError::no_cable()),
    }
}

/// Binds a USB listener, retrying until `deadline` while the port is
/// taken: a USB wait the app just cancelled (the home screen's, when a
/// computer is tapped) still holds it until its own wait ends, and a
/// session that just ended over the cable until its connection is closed.
async fn bind_by<L>(
    bind: impl Fn() -> Result<L, ib_transport::TransportError>,
    deadline: tokio::time::Instant,
) -> Result<L, InkbridgeError> {
    const RETRY: Duration = Duration::from_millis(50);
    loop {
        match bind() {
            Ok(listener) => return Ok(listener),
            Err(e) if tokio::time::Instant::now() + RETRY >= deadline => {
                return Err(InkbridgeError::connection(e));
            }
            Err(_) => tokio::time::sleep(RETRY).await,
        }
    }
}

#[cfg(test)]
mod local_network_tests {
    use super::*;

    #[test]
    fn the_local_network_is_wifi_first_without_cable_tunnels_or_mobile_data() {
        let ip = |s: &str| -> std::net::Ipv4Addr { s.parse().unwrap() };
        let found = local_network([
            ("lo".into(), ip("127.0.0.1")),
            ("rndis0".into(), ip("192.168.42.129")),
            ("eth0".into(), ip("10.1.0.5")),
            ("tun0".into(), ip("10.8.0.2")),
            ("rmnet_data0".into(), ip("100.64.1.2")),
            ("wlan0".into(), ip("10.200.71.98")),
            ("wlan1".into(), ip("169.254.1.1")),
            ("en0".into(), ip("10.200.71.98")),
        ]);
        assert_eq!(found, [ip("10.200.71.98"), ip("10.1.0.5")]);
    }
}

/// Whatever must stay alive with a session for QUIC to keep running.
#[expect(
    dead_code,
    reason = "held, never read: dropping the endpoint would stop QUIC"
)]
pub(crate) enum KeepAlive {
    Client(ClientEndpoint),
    Usb(TabletListener),
    Usbmux(UsbmuxListener),
}

impl std::fmt::Debug for KeepAlive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Client(_) => "KeepAlive::Client",
            Self::Usb(_) => "KeepAlive::Usb",
            Self::Usbmux(_) => "KeepAlive::Usbmux",
        })
    }
}

pub(crate) fn new_runtime() -> Result<tokio::runtime::Runtime, InkbridgeError> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("inkbridge-net")
        .enable_all()
        .build()
        .map_err(|e| {
            InkbridgeError::Transport(format!("Couldn't start the app's networking ({e})."))
        })
}

impl Session {
    /// Whether the session still holds its endpoint (and, on a cable, its
    /// port).
    #[cfg(test)]
    pub(crate) fn holds_link(&self) -> bool {
        self.keep
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    /// The computer's certificate fingerprint.
    pub(crate) fn host_fingerprint(&self) -> ib_transport::Fingerprint {
        self.connection.peer_fingerprint()
    }

    /// Whether another tablet took the computer over from this session.
    pub(crate) fn taken_over(&self) -> bool {
        self.taken_over.lock().is_ok_and(|g| g.is_some())
    }

    /// Runs `task` on the session's runtime (timers of the input code).
    pub(crate) fn spawn(&self, task: impl std::future::Future<Output = ()> + Send + 'static) {
        self.runtime.spawn(task);
    }
}

impl Session {
    /// Hello/pairing exchange on a fresh connection (either direction), then
    /// starts the session's background tasks. `take_over`: the user asked
    /// for this connection, so it takes the computer over from another
    /// tablet in session. `stop`, when cancelled, ends the handshake.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn establish(
        runtime: tokio::runtime::Runtime,
        keep: KeepAlive,
        connection: Connection,
        device_name: String,
        pairing: Option<([u8; ib_protocol::PAIRING_SECRET_LEN], String)>,
        screen: ClientScreen,
        take_over: bool,
        stop: Option<&crate::client::Attempt>,
    ) -> Result<Arc<Self>, InkbridgeError> {
        let (control, hello) = runtime.block_on(crate::client::unless_stopped(stop, async {
            let mut control = connection
                .open_control()
                .await
                .map_err(InkbridgeError::connection)?;
            let hello = ClientHello {
                version: PROTOCOL_VERSION,
                device_name,
                caps: Capabilities {
                    // Every Android device decodes H.264 in hardware.
                    video_codecs: vec![VideoCodec::H264],
                    max_width: screen.max_video().0,
                    max_height: screen.max_video().1,
                    max_fps: 60,
                    pen: PenFeatures {
                        pressure: true,
                        tilt: true,
                        rotation: false,
                        hover: true,
                        eraser: true,
                        barrel_button: true,
                    },
                },
                screen_width: screen.width,
                screen_height: screen.height,
            };
            let host = client_handshake(&mut control, hello, pairing, take_over).await?;
            Ok::<_, InkbridgeError>((control, host))
        }))?;

        let tasks = spawn_session_tasks(&runtime, control, &connection, hello.region);
        let keep = Arc::new(Mutex::new(Some(keep)));
        let (slot, closing) = (keep.clone(), connection.clone());
        runtime.spawn(async move {
            closing.closed().await;
            let link = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            tracing::debug!(?link, "the session's connection closed, its link let go");
            drop(link);
        });
        let video = hello.codec.map(|_| {
            spawn_video_receiver(
                &runtime,
                &connection,
                tasks.telemetry.clone(),
                tasks.control_tx.clone(),
            )
        });
        if hello.version.minor >= ib_protocol::ADDRESSES_MINOR {
            let addrs = listening_addresses();
            if !addrs.is_empty() {
                let _ = tasks.control_tx.send(ControlMessage::Addresses(addrs));
            }
        }
        let host = HostInfo {
            name: hello.host_name,
            address: connection.remote_addr().to_string(),
            usb: hello.transport == ib_protocol::TransportKind::Usb,
            region_width: hello.region.width,
            region_height: hello.region.height,
            region_x: hello.region.x,
            region_y: hello.region.y,
            display_x: hello.display.x,
            display_y: hello.display.y,
            display_width: hello.display.width,
            display_height: hello.display.height,
            pressure: hello.caps.pen.pressure,
            tilt: hello.caps.pen.tilt,
            hover: hello.caps.pen.hover,
            eraser: hello.caps.pen.eraser,
        };
        Ok(Arc::new(Self {
            pen: connection.pen(),
            runtime,
            keep,
            connection,
            control_tx: tasks.control_tx,
            seq: AtomicU32::new(0),
            closed: tasks.closed,
            host,
            region: tasks.region,
            displays: tasks.displays,
            keyboard: tasks.keyboard,
            key_names: tasks.key_names,
            native_touch: tasks.native_touch,
            pen_elsewhere: tasks.pen_elsewhere,
            taken_over: tasks.taken_over,
            video,
            telemetry: tasks.telemetry,
        }))
    }
}

/// A key on the tablet's extra-keys row or from its keyboard.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum TabletKey {
    Enter,
    Backspace,
    Delete,
    Tab,
    Escape,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    /// The Windows key / macOS Command on its own.
    Meta,
    /// F1..=F12.
    Function {
        number: u8,
    },
    /// One character, for shortcuts such as Ctrl+Z.
    Char {
        value: String,
    },
}

impl TabletKey {
    fn to_protocol(&self) -> Option<ib_protocol::Key> {
        use ib_protocol::Key;
        Some(match self {
            Self::Enter => Key::Enter,
            Self::Backspace => Key::Backspace,
            Self::Delete => Key::Delete,
            Self::Tab => Key::Tab,
            Self::Escape => Key::Escape,
            Self::Up => Key::Up,
            Self::Down => Key::Down,
            Self::Left => Key::Left,
            Self::Right => Key::Right,
            Self::Home => Key::Home,
            Self::End => Key::End,
            Self::PageUp => Key::PageUp,
            Self::PageDown => Key::PageDown,
            Self::Meta => Key::Meta,
            Self::Function { number } => Key::Function(*number),
            Self::Char { value } => {
                let mut chars = value.chars();
                let c = chars.next()?;
                if chars.next().is_some() {
                    return None;
                }
                Key::Char(c.to_lowercase().next().unwrap_or(c))
            }
        })
    }
}

/// Keys held during a [`TabletKey`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, uniffi::Record)]
pub struct KeyModifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub meta: bool,
}

/// Splits `text` into pieces of at most `max` bytes, on character
/// boundaries.
fn text_chunks(text: &str, max: usize) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let mut end = rest.len().min(max);
        while !rest.is_char_boundary(end) {
            end -= 1;
        }
        let (head, tail) = rest.split_at(end);
        out.push(head);
        rest = tail;
    }
    out
}

/// Background tasks of a session and the handles the app-facing side keeps.
struct SessionTasks {
    control_tx: mpsc::UnboundedSender<ControlMessage>,
    closed: Arc<AtomicBool>,
    region: Arc<Mutex<ib_protocol::Region>>,
    displays: Arc<Mutex<DisplayChoice>>,
    keyboard: Arc<AtomicBool>,
    key_names: Arc<Mutex<KeyNames>>,
    native_touch: Arc<AtomicBool>,
    pen_elsewhere: Arc<AtomicBool>,
    taken_over: Arc<Mutex<Option<String>>>,
    telemetry: Arc<Mutex<Telemetry>>,
}

/// What the computer has told the tablet, shared between the control
/// reader and the session's methods.
#[derive(Clone)]
struct HostState {
    region: Arc<Mutex<ib_protocol::Region>>,
    telemetry: Arc<Mutex<Telemetry>>,
    displays: Arc<Mutex<DisplayChoice>>,
    keyboard: Arc<AtomicBool>,
    key_names: Arc<Mutex<KeyNames>>,
    native_touch: Arc<AtomicBool>,
    pen_elsewhere: Arc<AtomicBool>,
    taken_over: Arc<Mutex<Option<String>>>,
    /// Set when the session ends.
    closed: Arc<AtomicBool>,
}

impl HostState {
    /// The state before any message from the computer, with the region
    /// from its hello.
    fn new(initial_region: ib_protocol::Region, closed: Arc<AtomicBool>) -> Self {
        Self {
            region: Arc::new(Mutex::new(initial_region)),
            telemetry: Arc::new(Mutex::new(Telemetry::default())),
            displays: Arc::new(Mutex::new(DisplayChoice::default())),
            keyboard: Arc::new(AtomicBool::new(false)),
            key_names: Arc::new(Mutex::new(KeyNames::default())),
            native_touch: Arc::new(AtomicBool::new(false)),
            pen_elsewhere: Arc::new(AtomicBool::new(false)),
            taken_over: Arc::new(Mutex::new(None)),
            closed,
        }
    }

    /// Takes in one message from the computer.
    fn apply(&self, msg: ControlMessage) {
        match msg {
            ControlMessage::Keyboard { available } => {
                self.keyboard.store(available, Ordering::Release);
            }
            ControlMessage::TouchGestures { native } => {
                self.native_touch.store(native, Ordering::Release);
            }
            ControlMessage::PenElsewhere { elsewhere } => {
                self.pen_elsewhere.store(elsewhere, Ordering::Release);
            }
            ControlMessage::Encoder {
                name,
                software,
                first_choice,
            } => {
                if let Ok(mut t) = self.telemetry.lock() {
                    t.encoder = encoder_note(&name, software, first_choice);
                }
            }
            ControlMessage::TakenOver { by } => {
                if let Ok(mut g) = self.taken_over.lock() {
                    *g = Some(by);
                }
                self.closed.store(true, Ordering::Release);
            }
            ControlMessage::KeyNames {
                meta,
                ctrl,
                alt,
                shift,
            } => {
                if let Ok(mut g) = self.key_names.lock() {
                    *g = KeyNames {
                        meta,
                        ctrl,
                        alt,
                        shift,
                    };
                }
            }
            ControlMessage::Displays { displays, current } => {
                if let Ok(mut g) = self.displays.lock() {
                    *g = DisplayChoice {
                        displays,
                        current: usize::from(current),
                    };
                }
            }
            ControlMessage::SetRegion(r) => {
                if let Ok(mut g) = self.region.lock() {
                    *g = r;
                }
            }
            ControlMessage::Pong {
                t0_us,
                t1_us,
                t2_us,
            } => {
                let t3 = ib_clock::now_us();
                if let Ok(mut t) = self.telemetry.lock() {
                    t.sync.add(ib_clock::Exchange {
                        t0: t0_us,
                        t1: t1_us,
                        t2: t2_us,
                        t3,
                    });
                }
            }
            _ => {}
        }
    }
}

/// Starts the control writer (so input handlers never block on the
/// network), the control reader (region updates from the computer) and a
/// connection watcher.
fn spawn_session_tasks(
    runtime: &tokio::runtime::Runtime,
    control: ib_transport::Control,
    connection: &Connection,
    initial_region: ib_protocol::Region,
) -> SessionTasks {
    let (control_tx, mut control_rx) = mpsc::unbounded_channel::<ControlMessage>();
    let closed = Arc::new(AtomicBool::new(false));
    let (mut sender, mut receiver) = control.split();

    let closed_writer = closed.clone();
    runtime.spawn(async move {
        while let Some(msg) = control_rx.recv().await {
            let goodbye = matches!(msg, ControlMessage::Goodbye);
            if sender.send(&msg).await.is_err() || goodbye {
                break;
            }
        }
        sender.close_send().await;
        tracing::debug!("the session's control channel closed");
        closed_writer.store(true, Ordering::Release);
    });

    let state = HostState::new(initial_region, closed.clone());
    let reader = state.clone();
    let conn = connection.clone();
    runtime.spawn(async move {
        while let Ok(msg) = receiver.recv().await {
            let taken_over = matches!(msg, ControlMessage::TakenOver { .. });
            reader.apply(msg);
            if taken_over {
                // The computer waits for this before it starts the other
                // tablet's session.
                conn.close("taken over");
                break;
            }
        }
    });

    // Clock sync: a ping per second (fast at first) keeps the offset fresh.
    let pinger = control_tx.clone();
    runtime.spawn(async move {
        for i in 0u32.. {
            if pinger
                .send(ControlMessage::Ping {
                    t0_us: ib_clock::now_us(),
                })
                .is_err()
            {
                break;
            }
            let pause = if i < 8 { 100 } else { 1000 };
            tokio::time::sleep(Duration::from_millis(pause)).await;
        }
    });

    let conn = connection.clone();
    let closed_watch = closed.clone();
    runtime.spawn(async move {
        conn.closed().await;
        tracing::info!("the connection to the computer closed");
        closed_watch.store(true, Ordering::Release);
    });

    SessionTasks {
        control_tx,
        closed,
        region: state.region,
        displays: state.displays,
        keyboard: state.keyboard,
        key_names: state.key_names,
        native_touch: state.native_touch,
        pen_elsewhere: state.pen_elsewhere,
        taken_over: state.taken_over,
        telemetry: state.telemetry,
    }
}

/// Receives the host's video stream into a small queue for the decoder.
/// The queue applies back-pressure to QUIC rather than dropping frames
/// (a dropped delta frame would corrupt the picture).
fn spawn_video_receiver(
    runtime: &tokio::runtime::Runtime,
    connection: &Connection,
    telemetry: Arc<Mutex<Telemetry>>,
    control_tx: mpsc::UnboundedSender<ControlMessage>,
) -> Mutex<mpsc::Receiver<VideoChunk>> {
    let (tx, rx) = mpsc::channel::<VideoChunk>(8);
    let conn = connection.clone();
    runtime.spawn(async move {
        let Ok(mut stream) = conn.accept_video().await else {
            return;
        };
        while let Ok(chunk) = stream.recv().await {
            let hint = telemetry
                .lock()
                .ok()
                .and_then(|mut t| t.on_video(&chunk, ib_clock::now_us()));
            if let Some(kbps) = hint {
                let _ = control_tx.send(ControlMessage::BitrateHint { kbps });
            }
            if tx.send(chunk).await.is_err() {
                break;
            }
        }
    });
    Mutex::new(rx)
}

#[cfg(test)]
mod tests {

    /// The log's latency summary covers every frame of its 10 s, once per
    /// period, and the next period starts afresh.
    #[test]
    fn the_latency_summary_comes_every_ten_seconds() {
        let mut p = super::Period::default();
        let mut summaries = Vec::new();
        // 30 fps for 25 s: frames 33 ms apart, the screen 40 ms behind,
        // except every tenth frame at 90 ms.
        for i in 0..750u64 {
            let now = 1_000_000 + i * 33_333;
            p.total.record_us(if i % 10 == 9 { 90_000 } else { 40_000 });
            p.frames += 1;
            if let Some(s) = p.summary_at(now) {
                summaries.push(s);
            }
        }
        assert_eq!(summaries.len(), 2, "{summaries:?}");
        let first = summaries[0];
        assert!((first.seconds - 10.0).abs() < 0.1, "{first:?}");
        assert!((first.fps - 30.0).abs() < 0.5, "{first:?}");
        assert!((first.screen_ms - 40.0).abs() < f32::EPSILON, "{first:?}");
        assert!(
            (first.screen_p95_ms - 90.0).abs() < f32::EPSILON,
            "{first:?}"
        );
        assert!((summaries[1].fps - 30.0).abs() < 0.5, "{:?}", summaries[1]);
    }

    /// The home screen's cancelled USB wait still holds the port for a
    /// moment: a tap's USB wait gets it once it is free.
    #[tokio::test]
    async fn the_usb_wait_takes_the_port_once_it_is_free() {
        let identity = Identity::generate().unwrap();
        let host = Identity::generate().unwrap().fingerprint();
        let first =
            UsbmuxListener::bind(&identity, "127.0.0.1:0".parse().unwrap(), [host]).unwrap();
        let addr = first.local_addr().unwrap();
        let freed = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            drop(first);
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let second = bind_by(|| UsbmuxListener::bind(&identity, addr, [host]), deadline).await;
        assert!(second.is_ok(), "{second:?}");
        freed.await.unwrap();
    }

    /// A port that stays taken fails at the deadline, not before or long after.
    #[tokio::test]
    async fn a_taken_port_fails_at_the_deadline() {
        let identity = Identity::generate().unwrap();
        let host = Identity::generate().unwrap().fingerprint();
        let held = UsbmuxListener::bind(&identity, "127.0.0.1:0".parse().unwrap(), [host]).unwrap();
        let addr = held.local_addr().unwrap();
        let started = tokio::time::Instant::now();
        let result = bind_by(
            || UsbmuxListener::bind(&identity, addr, [host]),
            started + Duration::from_millis(300),
        )
        .await;
        assert!(result.is_err());
        let took = started.elapsed();
        assert!(
            took >= Duration::from_millis(200) && took < Duration::from_secs(3),
            "{took:?}"
        );
    }

    /// The home screen's line after a take-over names the tablet and the
    /// computer; a tablet without a name is "another tablet".
    #[test]
    fn a_take_over_says_who_is_using_the_computer_now() {
        let notice = |by: &str, computer: &str| taken_over_notice(by.into(), computer.into());
        assert_eq!(notice("iPad", "Desk PC"), "iPad is using Desk PC now.");
        assert_eq!(
            notice("Lenovo TB331FC", "Studio"),
            "Lenovo TB331FC is using Studio now."
        );
        assert_eq!(notice(" ", "Studio"), "Another tablet is using Studio now.");
        assert_eq!(tablet_or_another("  "), "another tablet");
        assert_eq!(tablet_or_another("Pad"), "Pad");
    }

    /// The stats line names the encoder only for a fallback, software or
    /// hardware; the user's choice, even the CPU, is not one.
    #[test]
    fn the_encoder_is_named_only_when_it_is_not_the_first_choice() {
        assert_eq!(encoder_note("Enc A", false, true), None);
        assert_eq!(
            encoder_note("CPU (openh264)", true, true),
            None,
            "the CPU the user chose is no fall back"
        );
        assert_eq!(
            encoder_note("openh264", true, false).as_deref(),
            Some("software encoder")
        );
        assert_eq!(
            encoder_note("Enc B", false, false).as_deref(),
            Some("encoder: Enc B")
        );
        assert_eq!(
            encoder_note(" ", false, false).as_deref(),
            Some("another hardware encoder")
        );
    }

    /// The report carries the last encoder the computer named: none at
    /// first (and with computers before 0.9), then each change.
    #[test]
    fn the_report_follows_the_computers_encoder() {
        let region = ib_protocol::Region {
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        };
        let state = HostState::new(region, Arc::new(AtomicBool::new(false)));
        let encoder = |state: &HostState| state.telemetry.lock().unwrap().report().encoder;
        assert_eq!(encoder(&state), None);
        let tell = |name: &str, software, first_choice| {
            state.apply(ControlMessage::Encoder {
                name: name.into(),
                software,
                first_choice,
            });
        };
        tell("Enc A", false, true);
        assert_eq!(encoder(&state), None);
        tell("openh264", true, false);
        assert_eq!(encoder(&state).as_deref(), Some("software encoder"));
        tell("Enc B", false, false);
        assert_eq!(encoder(&state).as_deref(), Some("encoder: Enc B"));
        tell("Enc A", false, true);
        assert_eq!(encoder(&state), None, "back on the first choice");
    }

    #[test]
    fn long_text_is_split_on_character_boundaries() {
        let text = "ж".repeat(5); // 2 bytes each
        let parts = text_chunks(&text, 3);
        assert_eq!(parts, ["ж", "ж", "ж", "ж", "ж"]);
        assert_eq!(text_chunks("", 3), Vec::<&str>::new());
        assert_eq!(text_chunks("abcd", 3), ["abc", "d"]);
    }

    #[test]
    fn shortcut_characters_are_single_and_lowercase() {
        let key = |v: &str| TabletKey::Char { value: v.into() }.to_protocol();
        assert_eq!(key("Z"), Some(ib_protocol::Key::Char('z')));
        assert_eq!(key("ab"), None);
        assert_eq!(key(""), None);
    }
    use super::*;

    #[test]
    fn pairing_code_round_trip_and_errors() {
        assert!(matches!(
            parse_pairing_code("hello".into()),
            Err(InkbridgeError::InvalidCode(_))
        ));
        let id = generate_identity().unwrap();
        assert!(!id.cert_der.is_empty() && !id.key_der.is_empty());
    }

    #[test]
    fn stylus_sample_maps_to_protocol() {
        let s = StylusSample {
            t_us: 5,
            x: 0.25,
            y: 0.75,
            pressure: 0.5,
            tilt_x: 10.0,
            tilt_y: -10.0,
            rotation: 0.0,
            contact: PenContact::Contact,
            eraser: true,
            barrel_button: true,
        };
        let p = PenSample::from(s);
        assert_eq!(p.state, PenState::Contact);
        assert_eq!(p.tool, Tool::Eraser);
        assert!(p.buttons.contains(Buttons::BARREL));
    }
}

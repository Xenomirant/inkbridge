use serde::{Deserialize, Serialize};

use crate::{Capabilities, PenSample, ProtocolVersion, TransportKind, VideoCodec};

/// A rectangle in host desktop coordinates (physical pixels; may be negative
/// on multi-monitor setups).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Region {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// First message from the client once the encrypted connection is up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientHello {
    pub version: ProtocolVersion,
    /// Human-readable device name shown on the host ("Xiaoxin Pad 2024").
    pub device_name: String,
    pub caps: Capabilities,
    /// Physical screen size in pixels, used to pick the stream resolution.
    pub screen_width: u32,
    pub screen_height: u32,
}

/// Host reply when the session is accepted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostHello {
    pub version: ProtocolVersion,
    pub host_name: String,
    pub caps: Capabilities,
    /// Negotiated codec, or `None` for pen-only sessions.
    pub codec: Option<VideoCodec>,
    /// Desktop area the tablet maps onto.
    pub region: Region,
    /// The whole display the region lies on (bounds for the zoomable view).
    pub display: Region,
    pub transport: TransportKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RejectReason {
    IncompatibleVersion,
    NotPaired,
    /// Pairing attempted with a wrong or expired one-time secret.
    BadPairingSecret,
    Busy,
}

/// Length of the one-time pairing secret carried in the QR code.
pub const PAIRING_SECRET_LEN: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reject {
    pub reason: RejectReason,
    pub host_version: ProtocolVersion,
}

/// Phase of one finger in a [`ControlMessage::Touch`] frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TouchPhase {
    Down,
    Move,
    Up,
    /// The gesture was aborted (e.g. a pen came in range): no click/tap.
    Cancel,
}

/// One finger. `x`/`y` are normalised to the streamed region, like pen
/// coordinates; `id` is stable for the life of the finger.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TouchContact {
    pub id: u8,
    pub x: f32,
    pub y: f32,
    pub phase: TouchPhase,
}

impl TouchContact {
    /// Largest number of simultaneous fingers the protocol carries.
    pub const MAX: usize = 5;
}

/// A display the host can show.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayInfo {
    /// Name for the tablet's menu ("Built-in display").
    pub name: String,
    /// Its bounds, in the coordinates `SetRegion` uses while it is shown.
    pub bounds: Region,
}

/// Messages on the reliable control stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ControlMessage {
    /// First message from an unpaired client: proves it scanned the host's QR
    /// code. On success the host remembers the client's certificate.
    PairRequest {
        secret: [u8; PAIRING_SECRET_LEN],
        device_name: String,
    },
    PairAccepted {
        host_name: String,
    },
    ClientHello(ClientHello),
    HostHello(HostHello),
    Reject(Reject),
    /// Clock-sync probe (NTP-style); `t0_us` on the sender's clock.
    Ping {
        t0_us: u64,
    },
    /// Reply carrying the receiver's receive (`t1`) and send (`t2`) times.
    Pong {
        t0_us: u64,
        t1_us: u64,
        t2_us: u64,
    },
    /// Change the mapped/streamed desktop region. Sent by the host after a
    /// session starts and whenever the region changes (e.g. on rotation).
    SetRegion(Region),
    /// Client → host: show this part of the display (zoomable view), in
    /// desktop pixels. The host adjusts it (tablet aspect, inside the
    /// display, minimum size) and answers with `SetRegion`.
    RequestView(Region),
    /// Client → host: the tablet's usable area changed (rotation, split
    /// screen), in physical pixels. The host answers with `SetRegion`.
    Viewport {
        width: u32,
        height: u32,
    },
    /// Pen contact/tool/button transitions, mirrored reliably so state can
    /// never get stuck if the corresponding datagram is lost.
    PenTransition(PenSample),
    /// Multi-finger pinch/zoom frame, injected as native touch so the host
    /// OS zooms around the fingers. Every frame lists all fingers.
    Touch(Vec<TouchContact>),
    /// Two-finger scroll, touchpad style. `x`/`y`: centroid of the fingers,
    /// `dx`/`dy`: movement since the previous message (fingers down = positive
    /// `dy`), all normalised to the region like pen coordinates. `t_us` is
    /// the tablet's timestamp (velocity for acceleration and inertia);
    /// `end` marks the fingers lifting.
    Scroll {
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
        t_us: u64,
        end: bool,
    },
    /// Ask the host for an immediate keyframe (decoder reset, packet loss).
    RequestKeyframe,
    /// Bitrate hint from the client's congestion estimate, kbit/s.
    BitrateHint {
        kbps: u32,
    },
    Goodbye,
    /// Host → client (protocol 0.2+): the displays the tablet can choose
    /// from and the index of the one being shown. Sent when there is more
    /// than one, after the session starts and after every switch.
    Displays {
        displays: Vec<DisplayInfo>,
        current: u8,
    },
    /// Client → host (protocol 0.2+): show and draw on this display (an
    /// index into the last `Displays`). The host answers with `SetRegion`
    /// and `Displays`.
    SelectDisplay {
        index: u8,
    },
    /// Host → client (protocol 0.3+): whether the host can type for the
    /// tablet. Sent after the session starts; without it the client shows
    /// no keyboard. Only sent to clients of 0.3 or later.
    Keyboard {
        available: bool,
    },
    /// Client → host (protocol 0.3+, only if the host said `Keyboard`):
    /// type this text, at most [`crate::MAX_TEXT_LEN`] bytes.
    Text(String),
    /// Client → host (protocol 0.3+): press and release `key` while
    /// holding `modifiers`.
    Key {
        key: crate::Key,
        modifiers: crate::Modifiers,
    },
    /// Host → client (protocol 0.4+, after `Keyboard`): what the computer
    /// calls its modifier keys, for the tablet's key row (`⌘` on a Mac,
    /// `Win` on Windows). Only sent to clients of 0.4 or later.
    KeyNames {
        meta: String,
        ctrl: String,
        alt: String,
        shift: String,
    },
    /// Host → client (protocol 0.5+): whether two-finger gestures should
    /// arrive as plain `Touch` frames (`native`: the computer injects real
    /// touch where the fingers are, so its apps pan, zoom and rotate as on a
    /// touchscreen) instead of being told apart into `Scroll` and pinch
    /// `Touch` on the tablet. Sent once the session's video is settled;
    /// without it the client scrolls and pinches.
    TouchGestures {
        native: bool,
    },
    /// Host → client (protocol 0.6+), in place of `HostHello`: another
    /// tablet, `by`, is in session. The client answers `TakeOver` if its
    /// user asked for this connection (the session then moves to it and
    /// `HostHello` follows), or `Goodbye` and closes. Only sent to
    /// clients of 0.6 or later; older ones get `Reject` with `Busy`.
    InUse {
        by: String,
    },
    /// Client → host (protocol 0.6+), only in answer to `InUse`: end the
    /// other tablet's session and start this one.
    TakeOver,
    /// Host → client (protocol 0.6+): this session ends because `by` took
    /// the computer over. The client closes the connection once it has
    /// read it (the host closes it after a second otherwise). Only sent to
    /// clients of 0.6 or later.
    TakenOver {
        by: String,
    },
    /// Host → client (protocol 0.7+): whether the computer's one pen is on
    /// another tablet (`elsewhere`), so this tablet's strokes don't land
    /// until its pen takes it back, and the tablet draws no local ink. Sent
    /// when the pen moves to another tablet and when it comes back or is
    /// free, not with every sample; a session starts with `false`. Only sent
    /// to clients of 0.7 or later.
    PenElsewhere {
        elsewhere: bool,
    },
    /// Client → host (protocol 0.8+), once a session runs: where the tablet
    /// listens on the network while it connects ([`crate::TABLET_PORT`]),
    /// so the computer can dial it there next time when the tablet can't
    /// reach it (ADR-0017). At most [`MAX_ADDRESSES`]. Only sent to hosts of
    /// 0.8 or later.
    Addresses(Vec<std::net::SocketAddr>),
    /// Host → client (protocol 0.8+): the video encoder this session's
    /// picture comes from. `name` is the device the computer encodes on,
    /// as it lists them, `software` whether that is the CPU, and
    /// `first_choice` whether it is the encoder the host meant to use: the
    /// one its user chose, or else the first it tries, not one it fell
    /// back to. Sent when the session's first encoder starts and whenever
    /// another one takes over (a fall back to software, a rebuild on
    /// another encoder); the tablet may tell its user when the host fell
    /// back. Only sent to clients of 0.8 or later.
    Encoder {
        name: String,
        software: bool,
        first_choice: bool,
    },
}

/// Most addresses an `Addresses` message carries.
pub const MAX_ADDRESSES: usize = 4;

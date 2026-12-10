//! Golden wire bytes: one fixed byte string per kind of message, so a
//! change to the encoding (a field added, moved or retyped, a variant
//! inserted before another) fails here instead of breaking older peers.
//!
//! The tablet apps and the host may be of different versions, so the bytes
//! of a message that an older peer knows must stay as they are. How to
//! update this file on an intentional protocol change: see "Golden bytes"
//! in `docs/protocol.md`.

use ib_protocol::{
    Buttons, Capabilities, ClientHello, ControlMessage, DisplayInfo, FrameKind, HostHello, Key,
    Modifiers, PROTOCOL_VERSION, PenBatch, PenFeatures, PenSample, PenState, ProtocolVersion,
    Region, Reject, RejectReason, Tool, TouchContact, TouchPhase, TransportKind, VideoChunk,
    VideoCodec, decode, encode,
};

/// The protocol version these bytes were checked against. A version bump
/// fails [`goldens_were_checked_at_this_protocol_version`] until the list
/// below has been looked over for it.
const CHECKED_AT: ProtocolVersion = ProtocolVersion { major: 0, minor: 9 };

/// The version carried in the hellos and `Reject` below: fixed, so their
/// bytes stay when [`CHECKED_AT`] moves on.
const WIRE_VERSION: ProtocolVersion = ProtocolVersion { major: 0, minor: 6 };

/// Bytes as hex pairs separated by spaces ("0a ff").
fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// `msg` encodes to `golden` and decodes back from it. With
/// `IB_PRINT_GOLDENS=1` in the environment it prints the bytes instead of
/// comparing them (for updating this file).
#[track_caller]
fn check<T>(name: &str, msg: &T, golden: &str)
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let bytes = encode(msg).unwrap();
    assert_eq!(&decode::<T>(&bytes).unwrap(), msg, "{name} round trip");
    if std::env::var_os("IB_PRINT_GOLDENS").is_some() {
        println!("{name}\n\"{}\"", hex(&bytes));
        return;
    }
    assert_eq!(
        hex(&bytes),
        golden,
        "the wire bytes of {name} changed; see \"Golden bytes\" in docs/protocol.md"
    );
}

fn region() -> Region {
    Region {
        x: -1920,
        y: 0,
        width: 2560,
        height: 1440,
    }
}

fn caps() -> Capabilities {
    Capabilities {
        video_codecs: vec![VideoCodec::H264, VideoCodec::Hevc],
        max_width: 2560,
        max_height: 1600,
        max_fps: 60,
        pen: PenFeatures {
            pressure: true,
            tilt: true,
            rotation: false,
            hover: true,
            eraser: false,
            barrel_button: true,
        },
    }
}

fn sample() -> PenSample {
    PenSample {
        t_us: 1_000_000,
        x: 0.25,
        y: 0.75,
        pressure: 0.5,
        tilt_x: -30.0,
        tilt_y: 45.0,
        rotation: 90.0,
        state: PenState::Contact,
        tool: Tool::Eraser,
        buttons: Buttons::BARREL,
    }
}

/// One message of each kind of [`ControlMessage`], with its bytes.
#[expect(clippy::too_many_lines, reason = "one flat table of every kind")]
fn control_goldens() -> Vec<(ControlMessage, &'static str)> {
    use ControlMessage as M;
    vec![
        (
            M::PairRequest {
                secret: [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
                device_name: "Pad".into(),
            },
            "00 01 02 03 04 05 06 07 08 09 0a 0b 0c 0d 0e 0f 10 03 50 61 64",
        ),
        (
            M::PairAccepted {
                host_name: "PC".into(),
            },
            "01 02 50 43",
        ),
        (
            M::ClientHello(ClientHello {
                version: WIRE_VERSION,
                device_name: "Pad".into(),
                caps: caps(),
                screen_width: 2560,
                screen_height: 1600,
            }),
            "02 00 06 03 50 61 64 02 00 01 80 14 c0 0c 3c 01 01 00 01 00 01 80 14 c0 0c",
        ),
        (
            M::HostHello(HostHello {
                version: WIRE_VERSION,
                host_name: "PC".into(),
                caps: caps(),
                codec: Some(VideoCodec::H264),
                region: region(),
                display: Region {
                    x: -1920,
                    y: -360,
                    width: 1920,
                    height: 1080,
                },
                transport: TransportKind::Usb,
            }),
            "03 00 06 02 50 43 02 00 01 80 14 c0 0c 3c 01 01 00 01 00 01 01 00 ff 1d 00 80 14 a0 0b ff 1d cf 05 80 0f b8 08 01",
        ),
        (
            M::Reject(Reject {
                reason: RejectReason::NotPaired,
                host_version: WIRE_VERSION,
            }),
            "04 01 00 06",
        ),
        (M::Ping { t0_us: 300 }, "05 ac 02"),
        (
            M::Pong {
                t0_us: 300,
                t1_us: 1_000_000,
                t2_us: u64::MAX,
            },
            "06 ac 02 c0 84 3d ff ff ff ff ff ff ff ff ff 01",
        ),
        (M::SetRegion(region()), "07 ff 1d 00 80 14 a0 0b"),
        (M::RequestView(region()), "08 ff 1d 00 80 14 a0 0b"),
        (
            M::Viewport {
                width: 2560,
                height: 1600,
            },
            "09 80 14 c0 0c",
        ),
        (
            M::PenTransition(sample()),
            "0a c0 84 3d 00 00 80 3e 00 00 40 3f 00 00 00 3f 00 00 f0 c1 00 00 34 42 00 00 b4 42 01 01 01",
        ),
        (
            M::Touch(vec![
                TouchContact {
                    id: 0,
                    x: 0.25,
                    y: 0.5,
                    phase: TouchPhase::Down,
                },
                TouchContact {
                    id: 1,
                    x: 0.75,
                    y: 0.5,
                    phase: TouchPhase::Cancel,
                },
            ]),
            "0b 02 00 00 00 80 3e 00 00 00 3f 00 01 00 00 40 3f 00 00 00 3f 03",
        ),
        (
            M::Scroll {
                x: 0.5,
                y: 0.5,
                dx: 0.0,
                dy: -0.125,
                t_us: 42,
                end: true,
            },
            "0c 00 00 00 3f 00 00 00 3f 00 00 00 00 00 00 00 be 2a 01",
        ),
        (M::RequestKeyframe, "0d"),
        (M::BitrateHint { kbps: 8_000 }, "0e c0 3e"),
        (M::Goodbye, "0f"),
        (
            M::Displays {
                displays: vec![DisplayInfo {
                    name: "Main".into(),
                    bounds: region(),
                }],
                current: 0,
            },
            "10 01 04 4d 61 69 6e ff 1d 00 80 14 a0 0b 00",
        ),
        (M::SelectDisplay { index: 1 }, "11 01"),
        (M::Keyboard { available: true }, "12 01"),
        (M::Text("Hi ✍".into()), "13 06 48 69 20 e2 9c 8d"),
        (
            M::Key {
                key: Key::Char('c'),
                modifiers: Modifiers::CTRL.with(Modifiers::SHIFT),
            },
            "14 0f 01 63 03",
        ),
        (
            M::KeyNames {
                meta: "Win".into(),
                ctrl: "Ctrl".into(),
                alt: "Alt".into(),
                shift: "⇧".into(),
            },
            "15 03 57 69 6e 04 43 74 72 6c 03 41 6c 74 03 e2 87 a7",
        ),
        (M::TouchGestures { native: false }, "16 00"),
        (M::InUse { by: "Pad".into() }, "17 03 50 61 64"),
        (M::TakeOver, "18"),
        (M::TakenOver { by: "iPad".into() }, "19 04 69 50 61 64"),
        (M::PenElsewhere { elsewhere: true }, "1a 01"),
        (
            M::Addresses(vec!["10.200.71.98:27841".parse().unwrap()]),
            "1b 01 00 0a c8 47 62 c1 d9 01",
        ),
        (
            M::Encoder {
                name: "Enc B".into(),
                software: false,
                first_choice: false,
            },
            "1c 05 45 6e 63 20 42 00 00",
        ),
    ]
}

/// The position of `msg`'s kind among the variants. The match has no
/// wildcard, so a new variant doesn't compile until it gets a number here,
/// and then [`every_kind_of_control_message_has_a_golden`] wants its bytes.
fn kind(msg: &ControlMessage) -> usize {
    use ControlMessage as M;
    match msg {
        M::PairRequest { .. } => 0,
        M::PairAccepted { .. } => 1,
        M::ClientHello(_) => 2,
        M::HostHello(_) => 3,
        M::Reject(_) => 4,
        M::Ping { .. } => 5,
        M::Pong { .. } => 6,
        M::SetRegion(_) => 7,
        M::RequestView(_) => 8,
        M::Viewport { .. } => 9,
        M::PenTransition(_) => 10,
        M::Touch(_) => 11,
        M::Scroll { .. } => 12,
        M::RequestKeyframe => 13,
        M::BitrateHint { .. } => 14,
        M::Goodbye => 15,
        M::Displays { .. } => 16,
        M::SelectDisplay { .. } => 17,
        M::Keyboard { .. } => 18,
        M::Text(_) => 19,
        M::Key { .. } => 20,
        M::KeyNames { .. } => 21,
        M::TouchGestures { .. } => 22,
        M::InUse { .. } => 23,
        M::TakeOver => 24,
        M::TakenOver { .. } => 25,
        M::PenElsewhere { .. } => 26,
        M::Addresses(_) => 27,
        M::Encoder { .. } => 28,
    }
}

#[test]
fn control_messages_keep_their_bytes() {
    for (msg, golden) in control_goldens() {
        check(&format!("{msg:?}"), &msg, golden);
    }
}

/// postcard tags a variant by its position, so the first byte is the
/// kind's number: also checks that no variant moved.
#[test]
fn every_kind_of_control_message_has_a_golden() {
    let kinds: Vec<usize> = control_goldens().iter().map(|(m, _)| kind(m)).collect();
    let all: Vec<usize> = (0..kinds.len()).collect();
    assert_eq!(kinds, all, "one golden per kind, in variant order");
    for (msg, _) in control_goldens() {
        assert_eq!(usize::from(encode(&msg).unwrap()[0]), kind(&msg), "{msg:?}");
    }
}

/// A pen datagram is one encoded [`PenBatch`].
#[test]
fn a_pen_batch_keeps_its_bytes() {
    let hover = PenSample {
        t_us: 1_000_100,
        state: PenState::Hover,
        tool: Tool::Pen,
        buttons: Buttons(0),
        pressure: 0.0,
        ..sample()
    };
    check(
        "PenBatch",
        &PenBatch {
            seq: 7,
            samples: vec![sample(), hover],
        },
        "07 02 c0 84 3d 00 00 80 3e 00 00 40 3f 00 00 00 3f 00 00 f0 c1 00 00 34 42 00 00 b4 42 01 01 01 a4 85 3d 00 00 80 3e 00 00 40 3f 00 00 00 00 00 00 f0 c1 00 00 34 42 00 00 b4 42 00 00 00",
    );
    check("an empty PenBatch", &PenBatch::default(), "00 00");
}

/// A video chunk's header (everything before the payload) and the
/// payload's length prefix.
#[test]
fn a_video_chunk_keeps_its_bytes() {
    let chunk = |kind, payload: Vec<u8>| VideoChunk {
        frame_no: 1,
        kind,
        width: 1280,
        height: 800,
        capture_t_us: 5_000_000,
        encode_done_t_us: 5_004_000,
        payload,
    };
    check(
        "a keyframe VideoChunk",
        &chunk(FrameKind::Key, vec![0, 0, 0, 1, 0x67]),
        "01 00 80 0a a0 06 c0 96 b1 02 e0 b5 b1 02 05 00 00 00 01 67",
    );
    check(
        "a delta VideoChunk",
        &chunk(FrameKind::Delta, vec![0, 0, 0, 1, 0x41]),
        "01 01 80 0a a0 06 c0 96 b1 02 e0 b5 b1 02 05 00 00 00 01 41",
    );
}

#[test]
fn goldens_were_checked_at_this_protocol_version() {
    assert_eq!(
        PROTOCOL_VERSION, CHECKED_AT,
        "the protocol version changed: look the goldens over (docs/protocol.md, \"Golden bytes\") \
         and set CHECKED_AT"
    );
}

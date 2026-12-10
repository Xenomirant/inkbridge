# Inkbridge — Architecture

> Working title. Status: **draft v0.1** (2026-11-16). Decisions with lasting impact are recorded as ADRs in [`docs/adr/`](adr/).

## 1. What it is

Inkbridge turns a pen tablet (first target: Android tablets with an active stylus, e.g. Lenovo Xiaoxin Pad 2024 + Tab Pen Plus) into a **pen display for a desktop computer** running Windows, macOS or Linux:

- the desktop screen (or a chosen region/window) is **streamed to the tablet by default**;
- the pen's position, pressure, tilt, hover, buttons and eraser are **sent back and injected as native pen input** on the desktop;
- it works **over Wi-Fi or over a USB cable**;
- later: **handwriting → text** with error correction.

## 2. Goals and constraints

| # | Requirement | Consequence |
|---|---|---|
| G1 | Windows, macOS, Linux hosts | Platform code isolated behind traits; one shared core. |
| G2 | Screen streaming on by default | Low-latency hardware video encode/decode is a core subsystem, not an add-on. |
| G3 | Native pen input (pressure, tilt) | Per-OS injection backends; pen events are never "just mouse". |
| G4 | **No admin rights, no drivers, no adb by default; minimal system changes** | The default path uses only user-level OS APIs; unavoidable OS permissions are requested through the OS's normal consent prompt and explained in-app. Where a platform limit has **no user-level solution**, an opt-in **Advanced option** may use adb, a udev rule, vendor device software or an elevated helper — clearly labelled, never required for the basic experience. See §6. |
| G5 | Wi-Fi and USB | All transports are IP-based so one protocol stack serves both (ADR-0002). |
| G6 | Maintainable, transferable | Rust workspace, strict module boundaries, versioned protocol, CI on all platforms, docs + ADRs. |
| G7 | Secure by default | Pairing + mutual authentication + encryption. An unauthenticated pen-injection endpoint is equivalent to remote control of the PC and must never exist. |

**Non-goals (for now):** iPad client (kept possible by a platform-neutral protocol), internet/NAT traversal, multi-user sessions, audio streaming.

**Latency budget (pen-to-photon, target ≤ 50 ms on a good LAN, ≤ 35 ms over USB):**
pen sample → tablet send ≈ 2 ms · network ≈ 2–8 ms · host inject ≈ 1 ms · app redraw ≈ 8–16 ms · capture ≈ 2–8 ms · encode ≈ 3–6 ms · network ≈ 2–8 ms · decode + present ≈ 5–10 ms. The tablet also draws a **local predicted ink trail** so perceived latency is near zero (§5.4).

## 3. System overview

```
 ┌──────────────── Desktop host (Rust) ────────────────┐            ┌──────────── Tablet client (Android) ───────────┐
 │                                                     │            │                                                 │
 │  Capture ──► Encode (HW H.264/HEVC) ──┐             │  QUIC/TLS  │             ┌──► Decode (MediaCodec) ──► Surface│
 │  (WGC / SCK / PipeWire)               ├─► Session ◄─┼────────────┼─► Session ◄─┤                                   │
 │                                       │   (core)    │  Wi-Fi or  │   (core,    └─◄ Pen capture (MotionEvent) ◄── pen│
 │  Inject ◄── Coordinate mapper ◄───────┘             │  USB-IP    │    via FFI)        + local ink prediction       │
 │  (Win pointer / CGEvent / uinput…)                  │            │                                                 │
 │  UI: tray + settings window (Tauri)                 │            │  UI: Kotlin (Compose)                           │
 └─────────────────────────────────────────────────────┘            └─────────────────────────────────────────────────┘
```

The **same Rust core** (protocol, session state machine, transport, pairing) runs on both ends; Android calls it through generated Kotlin bindings (UniFFI). Platform-specific work (capture, encode, inject, decode, rendering, pen sampling) lives at the edges.

## 4. Repository layout

```
inkbridge/
├── Cargo.toml                 # workspace
├── crates/
│   ├── ib-protocol/           # wire types, versioning, codecs (no I/O)
│   ├── ib-transport/          # QUIC endpoints, discovery (mDNS), pairing, link selection
│   ├── ib-session/            # session state machine; glues streams together; platform-agnostic
│   ├── ib-capture/            # trait ScreenSource + backends (cfg-gated), SharedSource fan-out
│   ├── ib-encode/             # trait VideoEncoder + backends (MF / VideoToolbox / VA-API / software)
│   ├── ib-inject/             # trait PenSink + backends (Windows / macOS / Linux tiers)
│   ├── ib-geometry/           # coordinate mapping, multi-monitor, rotation, aspect fitting
│   ├── ib-ink/                # stroke model; later: recognition interfaces (§8)
│   ├── ib-host/               # host composition root: wires capture→encode→session→inject
│   └── ib-ffi/                # UniFFI bindings exposing ib-session/transport to Android
├── apps/
│   ├── desktop/               # Tauri app (tray, pairing QR, settings), depends on ib-host
│   └── android/               # Gradle project; Kotlin UI, MediaCodec, pen capture; uses ib-ffi
├── tools/                     # dev tools: fake tablet (CLI), latency probe, protocol fuzz targets
├── docs/
│   ├── architecture.md        # this file
│   └── adr/                   # architecture decision records
└── .github/workflows/         # CI matrix
```

**Dependency rule:** arrows only point inward — `apps → ib-host → {capture, encode, inject, session} → {transport, protocol, geometry, ink}`. `ib-protocol`, `ib-geometry`, `ib-ink` have **no** OS dependencies and **no** I/O, so they are trivially testable and reusable (including by a future iPad client).

## 5. Subsystems

### 5.1 Protocol (`ib-protocol`)
- Messages are Rust enums serialised with **postcard** (compact, `no_std`-friendly). A `ProtocolVersion` + **capability negotiation** at handshake (`codecs`, `max_resolution`, `pen_features`, `transport`) so old/new clients interoperate.
- Channels on one QUIC connection:
  - **control** — reliable bidirectional stream (hello, config, region selection, keep-alive);
  - **pen** — **QUIC datagrams** (unreliable, unordered, lowest latency). Each packet carries a sequence number and a small batch of samples (including Android "historical" samples), so a lost packet costs ≤ 1 frame of ink; *pen-up/down and button transitions are also mirrored on the control stream* so state can never get stuck;
  - **video** — one unidirectional stream per keyframe interval (stale data dropped by resetting the stream instead of head-of-line blocking).
- Pen sample: `{t_us, x, y (normalised 0..1 of the streamed region), pressure 0..1, tilt_x, tilt_y, rotation, hover, buttons, tool: Pen|Eraser}`.

### 5.2 Transport, discovery, pairing (`ib-transport`)
- **QUIC** via `quinn` (TLS 1.3, congestion control, datagrams, multiplexing in one UDP port).
- **Discovery:** mDNS/DNS-SD `_inkbridge._udp`; manual IP entry as fallback (some campus/corporate Wi-Fi blocks multicast or client-to-client traffic — the app must detect and explain this).
- **Pairing:** host shows a **QR code** containing host address(es), port, host certificate fingerprint and a one-time pairing secret. The tablet scans it, connects, and both sides authenticate (pinned self-signed certificates + SPAKE2/secret confirmation). Paired devices are remembered; nothing connects without pairing.
- **USB** (ADR-0002): the user enables Android's built-in **USB tethering**; the tablet and PC then share a private IP link over the cable with OS-built-in drivers (RNDIS/NCM). The transport sees it as just another interface and **prefers it automatically** when present (lower latency, no Wi-Fi interference). Caveat to handle in UX: some OSes may route internet through the tethered link — we document the toggle (Android “share connection” off / data saver) and detect the situation.
- **Connecting (tablet, `ib-ffi` `Client`):** the tablet dials the network (QUIC, TCP, `adb reverse`) and listens on its USB link (tethering, or `usbmuxd` on iPad, where the computer dials) at once. The handshake runs only on the link used, so the computer starts one session. When the cable is likely there, the network's connection is held unused for up to 2 s from the start, and the cable is used if the computer dials it by then. Likely means the computer reached the tablet over the cable last time, or an Android tethering interface is up and the computer has not been heard either way. A cable that stays silent through the head start gets none until the computer dials it again. Without a cable link, and on an iPad that has not yet heard the computer on the cable (it can't tell a cable is plugged in), the network is used at once. A session that starts over Wi-Fi moves onto the cable when the computer dials there.

### 5.3 Screen capture + encoding (`ib-capture`, `ib-encode`)

| OS | Capture (user-level) | Hardware encode | Permission |
|---|---|---|---|
| Windows 10 1903+ | Windows.Graphics.Capture | Media Foundation (NVENC/QSV/AMF via MF) | none (yellow capture border on some builds) |
| macOS 12.3+ | ScreenCaptureKit | VideoToolbox | the system picker (15.2+, ADR-0020), or Screen Recording |
| Linux Wayland | xdg-desktop-portal ScreenCast + PipeWire | VA-API (fallback: software) | portal dialog per session (can be persisted with restore token) |
| Linux X11 | XShm / XComposite | VA-API | none |

- Low-latency settings: no B-frames, CBR/VBR capped, short GOP + **intra-refresh**, encoder fed from GPU textures (zero-copy where possible), frame pacing on damage (static screen → no frames).
- Software fallback: OpenH264 (Cisco binary, patent-licensed) loaded at runtime.
- The tablet is told which encoder its picture comes from (protocol 0.9 `Encoder`, `EncoderInfo`):
  the device's name, software or not, and whether it is the one the host meant to use (the device
  chosen with `--encoder` or in Advanced, or else the backend list's first candidate; not one it fell
  back to after a failure or a given-up backend). The pipeline reports the encoder whenever a
  different one runs (start, fall back to software, a rebuild on another encoder), and the session
  passes it on. The tablet's core shows it in the stats line only when it isn't the one meant, so a
  smaller, slower picture has a reason.
- Default: stream the display that the region maps to, scaled to the tablet's resolution and aspect; user can pick a region or a single window.
- Displays per tablet (`ib-host/src/displays.rs`): each tablet, by its fingerprint, has its own shown
  display, extra-screen kind and size step, and extra-screen grace. It starts on the display it
  showed last (kept in `displays.txt` in the config folder), or on the main display if that one is
  gone or another tablet in session shows it. Each tablet that asks gets an extra screen of its
  own, up to as many as the backend can make at once (`DisplayBackend::max_screens`) and the host
  serves tablets (`max_sessions`). The backend makes each one for a `Slot`: a place below that
  number, and the tablet, so it can pick a monitor, serial or restore token per screen. A place
  has one screen at a time: a new one there is made only once the last one is gone from the OS
  (removing it can take a while, and another thread may do it), and a new screen goes to a free
  place whose last screen is gone first. Within that number no tablet's screen is taken by another.
  When every one is in use, a tablet that asks takes one: that of a tablet not in session first,
  else that of the tablet whose pen touched its screen longest ago (ADR-0014 decision 2's order).
  The model reads each session's last touch, the one admission reads, only then and never on the
  pen path. It changes hands once it was reshaped or made for that tablet. The
  Windows backend makes two, one per monitor of the Virtual Display Driver: the place picks a
  monitor that no other extra screen holds and where it goes, the first right of the computer's
  monitors and the second left of them, so one coming, going or turning never moves the other. The
  host keeps track of which monitors its extra screens hold, as Windows may put one on the desktop
  by itself, and takes such monitors off the desktop. A starting host takes the monitors no extra
  screen holds off the desktop (after a crash) only if its runner serves the control endpoint, so no
  other host runs whose extra screens they may be (ADR-0016, `ib-host/src/leftovers.rs`). macOS
  makes one per tablet, each `CGVirtualDisplay` with a serial of its tablet and kind, from the
  fingerprint, as macOS keeps a display's arrangement by its serial. So a macOS screen is never
  reshaped for another tablet: the tablet taking it gets a new one. GNOME makes one per tablet (a portal session and restore token
  each). A reshape may give
  a screen another id (Windows' driver restarts for a new shape), and the model takes that id. A
  new kind needs a new screen, so the old one goes first, and if making the new one fails, the
  tablet has none. A session passes its display to capture and to the pen thread. Nothing reads a host-wide
  choice. When one session changes the displays (right after the model changed, also when taking
  the extra screen failed, and before the OS makes a new extra screen when another tablet's was
  removed for it) or ends it tells the others, and a session whose display was taken or is
  gone moves to the main display and goes on; one without a picture tries again. Displays plugged in or out are not watched, so an unplugged display is noticed
  at the next such change.
- Each session runs on a task of its own, with its own capture and encoder. Without a hardware
  encoder, while two software encoders run, the one that started later gets a 1280×720 pixel budget
  and 30 fps ([ADR-0014](adr/0014-several-tablets.md), decision 6), and the full ones again once it
  runs alone. On Linux with Wayland the portal gives one stream of the main display, and every
  session showing it reads that stream through one `ib_capture::SharedSource` (ADR-0014 step 6): one
  capture, opened with the first session and dropped with the last, capturing the rectangle around
  the sessions' regions. The newest frame is shared by `Arc`, with no queue, and each session cuts
  its own region at its own pace. The session waiting for a frame while no other reads pulls it for
  all, so a frame passes no extra thread, and a session alone gets it without a copy.
- An idle tablet gets at most 30 fps (`ib-host/src/idle.rs`, ADR-0014 decision 8): one whose pen
  hasn't touched or hovered for 3 s, while another tablet's pen has. Each session's datagram task
  notes the time of its pen's use in two atomics after the batch went to the pen thread, and the
  video thread reads them before each frame, so the first frame after its next touch or hover goes
  out at the full rate. With one session nothing changes.

### 5.4 Tablet client (`apps/android`)
- Kotlin + Jetpack Compose UI; **SurfaceView** with `MediaCodec` low-latency decode (`KEY_LOW_LATENCY`), presented as soon as decoded.
- Pen capture from `MotionEvent` (`TOOL_TYPE_STYLUS/ERASER`, `AXIS_PRESSURE`, `AXIS_TILT`, `AXIS_ORIENTATION`, hover events, `getHistorical*` for full sample rate); `requestUnbufferedDispatch` to avoid 60 Hz batching.
- **Local ink prediction:** draw the stroke immediately on a transparent overlay (Android `androidx.input` motion prediction + front-buffered rendering), and fade it once the real desktop frame containing that ink arrives. This hides network + encode latency.
- Fingers go to the shared core ([ADR-0018](adr/0018-one-finger-touch.md)). With no pen around and a computer that takes real touch, every finger touches it at once as on its own touchscreen (up to five contacts; the pen coming near cancels them, so nothing clicks). Near the pen one finger does nothing (palm rejection) and two fingers scroll or zoom, or move the tablet's own view in View mode. A palm the OS rejects is cancelled on its own, and every pen lift asks the core whether the pen left range, for pens that never hover.
- Minimum Android 11 (API 30), so low-latency decode and front-buffered rendering are always available.
- No root, no adb, distributed as a normal APK (store + direct download, as Google Play isn't available on China-market tablets).

### 5.5 Pen injection (`ib-inject`)
`trait PenSink { fn caps(&self) -> PenCaps; fn emit(&mut self, s: &PenSample, target: Point) -> Result<()>; }` — selected at runtime by capability probing, best tier first.

| OS | Tier 1 (preferred) | Fallback | Admin? |
|---|---|---|---|
| Windows | `InjectSyntheticPointerInput` with `PT_PEN` — real pen with pressure/tilt/eraser; Windows Ink & handwriting work | `SendInput` mouse | **No.** (UIPI: can't drive elevated windows unless host is elevated — documented.) |
| macOS | `CGEvent` mouse events with tablet sub-type (pressure, tilt) + proximity events | plain mouse | No; needs **Accessibility** permission (one-time OS prompt). True virtual HID would need DriverKit entitlement — out of scope. |
| Linux | `uinput` virtual tablet (`BTN_TOOL_PEN`, `ABS_PRESSURE`, tilt) — works on X11 and Wayland | libei / RemoteDesktop portal (no root; pointer-only until tablet support lands) · X11 XTest | uinput needs write access to `/dev/uinput` (one-time udev rule — offered, never required). |

The host has one sink, on one high-priority pen thread (`ib-host/src/pen_thread.rs`). Inputs reach it
tagged with their session, and each session has its own pen stream reassembler, region, display,
finger gestures and scrolling, since every tablet has its own clock and sequence numbers. The
computer has one pen, so one session holds it and only its input reaches the sink
([ADR-0014](adr/0014-several-tablets.md), decisions 4 and 5):
- A hovering pen takes only a free pen.
- A pen touching its screen takes the pen from a holder that is only hovering or out of range, never
  in the middle of a stroke.
- Fingers (touch and scrolling) from another tablet are dropped while the holder's stroke runs.
  Otherwise they take the pen, so that the sink is on that tablet's display.
- Keys and text always go through.

Hand-over takes the old holder's pen out of proximity, puts the sink on the new holder's display if it
differs, and then injects the new sample. A session tells the sink what its display is (which
extra screen, with its own input on Linux) when it starts showing it, so hand-over looks nothing up
and starts no process. The sink keeps what it was told per extra screen, so each tablet's pen
reaches its own. On Linux with uinput each extra screen has its own pen and touchscreen devices
(product ids per place, freed once the screen is gone), mapped once by GNOME off the pen thread,
so switching displays is switching devices. A session that leaves releases the sink only if it held the
pen. The holder's input needs no lookup, so the pen path costs the same as with one session.
A session of a tablet of protocol 0.7 or later watches the pen: after the input that moved the pen
is handled, the pen thread tells each watching session whether another session holds it, and the
session sends the tablet `PenElsewhere` (`docs/protocol.md`). That happens only when it changes for
that session, so the holder's samples cost nothing more.

Touch frames reach the OS as touchscreen contacts that start and end at any time. On Windows the
primary contact (the one apps take as the mouse) is the one that went down while no other was down,
for its whole life; after it lifts no contact is primary until every finger is up
(`ib-inject/src/primary.rs`, [ADR-0018](adr/0018-one-finger-touch.md) decision 9). The Linux
backends lift a cancelled contact like an ended one.

### 5.6 Geometry (`ib-geometry`)
Normalised tablet coordinates → streamed region → desktop global coordinates, handling multi-monitor layouts, DPI scaling, rotation and letterboxing. Pure functions, exhaustively unit/property tested.

### 5.7 Host app (`apps/desktop`)
Tauri (Rust backend + small web UI): tray icon, pairing QR, display/region picker, transport status (Wi-Fi/USB, latency), permission checklist with "why" explanations. Runs as a normal user process; optional autostart via per-user mechanisms only.

### 5.8 Sessions (`ib-host/src/server.rs`)
The host keeps a session map keyed by the tablet's certificate fingerprint and runs up to
`max_sessions` sessions at once ([ADR-0014](adr/0014-several-tablets.md)). The limit is 1 unless the
host setting "Several tablets at once" is on (the desktop window's Advanced section, or
`--several-tablets`), then 2 unless set otherwise. Its default is decided once two-tablet latency is
measured. Each session has its own connection, control loop, video pipeline, display choice, pen
session id, status entry and round trip. A session's control loop waits for the tablet's next
message or a command from another session (`DisplaysChanged`, `Stop`). Reading the control stream
is cancel-safe (the receiver keeps the bytes of a frame read so far), so a command that comes while
a message is half there loses nothing of it. Shared: the pen thread with its arbiter (§5.5), the
display model (§5.3), the pairing store and the cable links. The display model is locked only to
decide and to record: the OS makes or reshapes an extra screen without the lock (GNOME waits for
the user's answer to its dialog), and of two requests at once for the same screen the newer one
wins. One function, `admit`
(`server/admission.rs`), places an authenticated tablet: it starts beside the others while there is
room, replaces its own session, takes over the session whose pen touched its screen longest ago if
its user asked, and is told who is in session (`InUse`) or `Busy` otherwise. The cable links ask for
the paired tablets not in session and for the tablets in session over Wi-Fi. While sessions run
they dial each device at most every 3 s, but when a paired tablet connects over the network they
look at once and dial every device on the cable, so a tablet that holds that connection for its
cable (§5.2) gets the cable within its head start. `HostStatus::tablets`
lists the tablets in session, which the tray and the window show.

## 6. Permissions matrix (the "no scary setup" promise)

| | Windows | macOS | Linux |
|---|---|---|---|
| Install | per-user installer (no UAC) | drag-to-Applications, notarised | AppImage / Flatpak |
| Screen | — | system picker, or Screen Recording (ADR-0020) | portal dialog (Wayland) |
| Input | — | Accessibility prompt | optional udev rule for pressure; otherwise reduced features |
| Firewall | per-user firewall prompt may appear for UDP listen | — | — |
| Admin / drivers / adb | **not required for the default path** | **not required for the default path** | **not required for the default path** |

**Advanced options** (opt-in, labelled "Advanced", each with an in-app explanation of what it changes and how to undo it). They exist only where the default path hits a platform limit:

| Option | Overcomes | Platforms |
|---|---|---|
| adb port forwarding over USB | No NCM tethering (e.g. Android tablet → Mac over USB); networks blocking all peer traffic | Android client, any host |
| uinput udev rule (one-time, needs root) | No pressure/tilt on Linux without uinput (until libei stylus support lands) | Linux host |
| Apple Mobile Device Support (via the free Apple Devices app) | iPad over USB on Windows | Windows host + iPad |
| Elevated helper / uiAccess build | Pen input into elevated (admin) windows (UIPI) | Windows host |
| Firewall rule / interface-metric fix | Campus firewalls, tethering hijacking the default route | Windows/Linux host |

## 6a. Platform compatibility

Every client works with every host; the protocol doesn't depend on platform. Wi-Fi works for every pair. USB differs:

| | Wi-Fi | USB (default) | USB (Advanced) | Pen pressure |
|---|---|---|---|---|
| Android → Windows | ✅ | ✅ USB tethering (RNDIS) | adb | ✅ full |
| Android → Linux | ✅ | ✅ USB tethering | adb | ✅ with uinput option / pointer-only otherwise |
| Android → macOS | ✅ | ✅ only if the device tethers via NCM (e.g. Pixel 6+) | **adb** (needed for RNDIS-only tablets such as TB331FC) | ⚠️ app-dependent (CGEvent) |
| iPad → macOS | ✅ | ✅ usbmuxd (built in) | — | ⚠️ app-dependent |
| iPad → Windows | ✅ | ✅ once Apple Devices app is installed | — | ✅ full |
| iPad → Linux | ✅ | ✅ libimobiledevice/usbmuxd | — | as Linux above |

## 7. Engineering practices
- **Rust:** stable toolchain pinned via `rust-toolchain.toml`; `rustfmt` + `clippy -D warnings`; `thiserror` in libraries, `anyhow` only in binaries; `tracing` for structured logs; `tokio` runtime confined to `ib-transport`/`ib-host`.
- **Boundaries:** every OS integration behind a trait with a **fake implementation** used in tests; `#[cfg(target_os = …)]` only inside backend modules.
- **Tests:** unit tests per crate; `proptest` for geometry and protocol round-trips; `cargo fuzz` targets for message decoding; an **end-to-end loopback test** (fake capture → real encode/transport → fake tablet in `tools/`) runs in CI on all three OSes; latency probe tool for manual benchmarks.
- **Android:** Kotlin, ktlint/detekt, unit tests + instrumented tests for the pen pipeline; UniFFI bindings generated in the Gradle build.
- **CI:** GitHub Actions matrix (windows-latest, macos-latest, ubuntu-latest + Android build); `cargo-deny` for licences/advisories; release builds signed (Windows Authenticode, Apple notarisation — both have yearly costs).
- **Process:** small PRs, conventional commits, semver for app + protocol version, CHANGELOG, ADR for every decision that is expensive to reverse.

## 8. Handwriting → text (later)
Kept out of the first milestones, but designed for now:
- `ib-ink` stores strokes as vector data (points + pressure + time), independent of the video path, so recognition never depends on pixels.
- `trait Recognizer { fn recognize(&self, strokes: &[Stroke], hints: &Context) -> Vec<Candidate>; }` with candidates + confidence, enabling **error correction UI** (pick alternative, scratch-out to delete, insert caret gestures).
- Candidate backends: on-tablet ML (e.g. ML Kit Digital Ink — note Google-service availability on China-market tablets), OS recognisers (Windows Ink handles this natively once pen injection works), or a bundled open model (ONNX) for macOS/Linux parity.
- Output: typed into the focused desktop app via the injection layer's keyboard path.

## 9. Milestones
| | Scope | Exit criterion |
|---|---|---|
| M0 | Workspace, protocol, CI, fake tablet tool | CI green on 3 OSes |
| M1 | Pen-only over Wi-Fi (no video), Windows + Linux(uinput), pairing | Pressure-sensitive strokes in Krita/OneNote |
| M2 | Screen streaming (Windows first), local ink prediction | ≤ 50 ms pen-to-photon on LAN |
| M3 | USB tethering transport + auto-preference | ≤ 35 ms over USB |
| M4 | macOS host (SCK + CGEvent), Linux Wayland capture | Feature parity table green |
| M5 | Handwriting → text + correction UI | Usable for note-taking |
| M6 | Packaging, signing, auto-update, docs site | Public beta |

## 10. Open questions
1. ~~Licence model~~ — **resolved:** GPL-3.0-or-later + App Store permission (ADR-0004).
2. ~~iPad client~~ — **resolved:** in scope for M4 (a borrowed iPad for testing); protocol and core are shared.
3. ~~Product name~~ — **resolved:** Inkbridge.
4. ~~Encoding approach~~ — **resolved:** native OS encoders (ADR-0005).
5. Distribution channel for the Android app in China (no Google Play on PRC tablets): direct APK, Lenovo/Huawei/Xiaomi stores, F-Droid?

## 11. Risks
| Risk | Mitigation |
|---|---|
| Campus/corporate Wi-Fi blocks peer traffic or multicast | Detect + recommend USB tethering; manual IP; hotspot mode |
| USB tethering steals the PC's default route | Detect; guide user to disable tablet's upstream sharing; prefer link-local addresses |
| macOS apps ignoring CGEvent tablet pressure | Test matrix of popular apps; document; future DriverKit path if commercial |
| Linux Wayland fragmentation | Tiered backends; portal-first; uinput opt-in |
| Encoder latency/quality varies per GPU | Per-vendor presets, runtime fallback, telemetry-free local latency probe |

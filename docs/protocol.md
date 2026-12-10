# Inkbridge protocol (v0.1)

Source of truth: the `ib-protocol` crate. This document explains it; if they disagree, the code wins and this file gets fixed.

## Connection
One QUIC connection (TLS 1.3, certificates pinned at pairing) per session, on a single UDP port. A TCP+TLS fallback carries the same messages when UDP is blocked or only TCP is carried (`adb reverse`): see below and ADR-0009.

| Channel | QUIC primitive | Payload | Reliability |
|---|---|---|---|
| Control | bidirectional stream, opened by the client | `ControlMessage`, each prefixed with its length (`u32` big-endian) | reliable, ordered |
| Pen | datagrams (client → host) | one `PenBatch` per datagram (≤ 24 samples, ≤ 1200 bytes) | unreliable; `seq` drops duplicates and reordering |
| Video | unidirectional streams (host → client), one per keyframe interval | `VideoChunk`s, each prefixed with its length (`u32` big-endian) | reliable within a stream; stale streams are reset |

Encoding: [postcard](https://postcard.jamesmunns.com/) (compact, varint-based). Each message must decode with no trailing bytes and be at most `MAX_MESSAGE_LEN` (8 MiB).

## Handshake
1. Client → `ClientHello { version, device_name, caps, screen_width, screen_height }`.
2. Host checks `version.major`, and that the client's certificate is paired:
   - OK → `HostHello { version, host_name, caps, codec, region, transport }`;
   - otherwise → `Reject { reason, host_version }` and the connection closes.
3. Both sides use the intersection of their `PenFeatures`; `codec` is the first entry in the host's preference list that the client also supports (`None` = pen-only session).

A peer that hasn't opened its control stream and passed step 2 (pairing included, and its answer to `InUse` below) within 5 s of connecting is dropped. Peers authenticate while a session runs, so a silent connection keeps nobody out. At most one unpaired peer is authenticated at a time: another one arriving meanwhile is closed as `busy`, and paired tablets never wait for unpaired ones. A peer arriving while the host's pairing store is busy for a moment (a tablet being saved) can't be told apart yet: at most two of those authenticate at a time, so strangers don't get around the cap that way and paired tablets aren't turned away for it.

## Another tablet in session (0.6)
By default the host serves one tablet at a time, and a tablet whose user asks for the computer takes it over. With the host setting "Several tablets at once" (ADR-0014) it serves up to N tablets (2 unless set), each in a session of its own. A paired tablet that passes step 2 while the host has room gets `HostHello` and its session starts beside the others; nothing changes on the wire. A tablet whose pen hasn't touched or hovered for 3 s gets at most 30 frames a second while another tablet's pen is in use, and the full rate again from its next touch or hover. The rules below apply when the host is full (with the setting off: while one tablet is in session), and the session a newcomer would take over is the one whose pen touched its screen longest ago (a pen not used yet first, then the oldest session). When a paired tablet has passed step 2 while the host is full:
- **The same tablet** (same certificate) replaces its own session without being asked: the app restarted, the network changed, or the session moves onto the USB cable.
- **A client of 0.6 or later** gets `InUse { by }`, the name of the tablet whose session it would take over, instead of `HostHello`. If its user asked for this connection (tapped the computer, or scanned its code), it answers `TakeOver`. The host then sends `TakenOver { by }` with the new tablet's name to the old tablet (only if it is 0.6 or later, older apps just see the session end), waits up to a second for that tablet to close the connection (closing it first could drop the message unread), ends the session and continues the handshake with `HostHello`. Connections the app makes on its own (waiting for a computer on the cable, reconnecting, moving onto the cable) answer `Goodbye` and close, and the app tells its user that the computer is in use by `by`. The old tablet's reconnects are of that kind, so it doesn't take the computer back.
- **A client before 0.6** can't say whether its user asked. It gets `Reject { Busy }` at once, unless it paired with the code on screen in this connection, which counts as asking. Treating its reconnects as asking would let two tablets take the computer from each other in a loop.
- **Pairing** with the valid secret is asking, whatever the version: the host doesn't send `InUse` then.

Older hosts send no `InUse`: a 0.6 client there waits until the other session ends, as before. Older clients never get the new messages.

## The pen on another tablet (0.7)
With several tablets in session the computer has still one pen, and one tablet holds it (ADR-0014,
`docs/architecture.md` §5.5). A tablet whose pen touches its screen while another tablet's stroke
runs is not drawn, and its local ink would show a stroke that never lands. So the host sends
`PenElsewhere { elsewhere: true }` to a tablet when the pen moves to another tablet (or another
tablet takes the free pen), and `PenElsewhere { elsewhere: false }` when its own pen takes it back or
the tablet holding it leaves. It is sent at hand-over, never with a sample. A session starts as
`false`, and a tablet that starts while another holds the pen is told at once. While `elsewhere`,
the tablet draws no local ink (it keeps the points, so a stroke that takes the pen back shows its
trail once `false` arrives) and may say so in its status line. Only sent to clients of 0.7 or
later; older ones keep drawing their ink, as before.

## The computer dials the tablet (0.8, ADR-0017)
Either side can open the connection; the roles above stay the same (the tablet opens the control stream, sends `ClientHello`, and pairs with `PairRequest`). The computer dials a tablet on the USB cable (tethering, `usbmuxd`), and on the network where the tablet can't reach the computer (its firewall blocks incoming connections):
- While a connection its user asked for, or a reconnect, is under way, the tablet listens on UDP **27841** (`TABLET_PORT`; any free port if that is taken) on its local network, accepting only the computer it connects to (pinned certificate). It still dials the computer itself; it keeps whichever connection completes first.
- In every session with a host of 0.8 or later, the tablet sends `Addresses(Vec<SocketAddr>)`: its local-network IPv4 addresses with port 27841 (not the USB link's, tunnels' or mobile data's), at most `MAX_ADDRESSES` (4). The host keeps them with the pairing and dials each paired tablet not in session there, each address at most every 3 s, accepting only paired tablets.
- **Tablet code.** When a connection the user asked for gets no answer for 3 s, the tablet shows its address as a code and waits up to 3 minutes. The code is Crockford base32 (digits and capitals without I, L, O, U; typed I and L read as 1, O as 0; case, spaces and dashes ignored), in groups of four: 8 characters for an IPv4 address and port 27841 (32 address bits, then a CRC-8 of the 6 address and port bytes, polynomial 0x07), or 12 for another port (address, 16-bit port, CRC-12, polynomial 0x80F). The computer's user types it there (`ib_protocol::tablet_code`); the host dials that address. While pairing is open it accepts any tablet certificate on that connection, and the tablet is then admitted by the pairing secret, as if it had connected in; otherwise only paired tablets.

## The video encoder (0.9)
A session with video tells the tablet which encoder its picture comes from:
`Encoder { name, software, first_choice }`. `name` is the device the computer encodes on, as
`--list-encoders` and the desktop app's Advanced section name it, `software` says that is the CPU,
and `first_choice` says it is the encoder the host meant to use: the one the user chose (with
`--encoder` or in Advanced), even the CPU, or without a choice the first the host tries (ADR-0015).
An encoder the host fell back to (the chosen or first one failed, its backend was given up, or
capture fell back to the CPU) is not. The host sends it once the session's first encoder runs and
again whenever a different one takes over: a fall back to the software encoder, a rebuild that lands
on another encoder, or a new picture (another display) whose encoder differs; a rebuild on the same
encoder sends nothing. The tablet keeps the last one and, when it is not the first choice, says so
in its stats line ("software encoder", or "encoder: <name>"), which explains a smaller picture or a
lower frame rate. A session on the first choice shows nothing more. `Encoder` comes after `Addresses` (tag 28) and
is only sent to clients of 0.9 or later; older ones never learn the encoder, and a client of a host
that doesn't send it shows nothing.

## Running session
- **Pen:** the client sends `PenBatch` datagrams as soon as samples arrive. Each `PenSample` has coordinates normalised to the streamed region (`0..=1`), pressure, tilt, rotation, state (`Hover`/`Contact`/`OutOfRange`), tool and buttons. Every change of state, tool or buttons is **also** sent as `ControlMessage::PenTransition` on the reliable stream, so a lost datagram can never leave the pen "stuck down". The host sanitises every sample before injecting it.
- **Clock sync:** either side sends `Ping { t0 }` about once a second, and the peer answers `Pong { t0, t1, t2 }`. `ib-clock::ClockSync` keeps a min-RTT estimate of the offset.
- **Video:** `VideoChunk { frame_no, kind, capture_t_us, encode_done_t_us, payload }` with an Annex-B bitstream. The client may send `RequestKeyframe` (decoder reset, loss) and `BitrateHint`.
- **Region:** either side may send `SetRegion` to change the mapped desktop area.
- **Displays (0.2):** a host with more than one display sends `Displays` (names, bounds, the one
  shown) after the hello and after every change. The client may send `SelectDisplay` with an index
  into that list; the host answers with `Displays` and then `SetRegion`, and the video restarts with
  a keyframe. Hosts send `Displays` only to clients whose hello says 0.2 or newer. A host that
  can make the tablet an extra screen ends the list with its offers (entries without a size);
  choosing one adds a display, which then appears in the list as the current one. The host
  remembers each tablet's choice and starts its next session there. The list holds the displays and
  the tablet's own extra screen, not another tablet's. With several tablets in session, the host
  resolves a `SelectDisplay` index against the list it last sent to that tablet. Each tablet that
  asks gets an extra screen of its own while the host can make one more. When it can't (on Windows
  after the second extra screen, on macOS and Linux once every tablet the host serves at once has
  one), one tablet's choice can change another's display: a
  tablet that asks for an extra screen takes one, and the tablet that had it gets `Displays` with
  the main display as the current one, then `SetRegion`, and its session goes on there (it is never
  closed for this). A tablet whose display was unplugged
  moves there too, when another tablet next changes the displays or leaves (the host doesn't watch
  for displays plugged in or out yet), or when it chooses again.
- **End:** `Goodbye`, then close; a host whose session another tablet takes over sends `TakenOver` instead (0.6). Hosts release the pen (`PenSink::release`) on any disconnect.

## Versioning
`PROTOCOL_VERSION` (currently 0.9). A bump of `minor` adds optional fields or messages that old peers can ignore through capability negotiation; a bump of `major` is breaking. Until 1.0, any minor bump may also be breaking.

### Golden bytes
`crates/ib-protocol/tests/golden.rs` holds the encoded bytes of one message of each kind (every
`ControlMessage` variant, a `PenBatch` datagram, a `VideoChunk`), so a change to the wire fails a
test. postcard tags enum variants by position and writes struct fields in order, so inserting a
variant before another or adding or moving a field changes these bytes, and so may retyping one. A new
`ControlMessage` variant doesn't compile there until it gets the next number in `kind`, and then the
test wants its bytes.

On an intentional protocol change:
1. Messages an older peer knows must keep their bytes: add new variants at the end and new messages
   as new variants, and leave the existing goldens alone. Add a golden for each new message.
2. Only a change that breaks older peers (a `major` bump, or a breaking minor bump before 1.0)
   changes existing goldens. Print the current bytes with
   `IB_PRINT_GOLDENS=1 cargo test -p ib-protocol --test golden -- --nocapture --test-threads=1`,
   check that only the messages you meant changed, and paste them in.
3. Set `CHECKED_AT` in the test to the new `PROTOCOL_VERSION`: the test fails after a version bump
   until the goldens have been looked over.

## Keyboard (0.3)
A host that can type sends `Keyboard { available }` after the hello, only to clients of 0.3 or later
(older ones stop reading at an unknown message). The client then shows its keyboard and sends
`Text(String)` for committed text (at most 4096 bytes per message, any language; `\n` = Enter) and
`Key { key, modifiers }` for keys without a character and shortcuts (`Char(c)` + Ctrl/Alt/Shift/Meta).
The host injects them on the pen thread, so typing and pen strokes stay in order. Windows types text
as Unicode characters (`KEYEVENTF_UNICODE`), macOS as characters attached to key events
(`CGEventKeyboardSetUnicodeString`), both independent of the keyboard layout. Linux hosts announce
`available: false` until their backend implements it.

**Key names (0.4):** after `Keyboard { available: true }` a host sends `KeyNames { meta, ctrl, alt,
shift }`, what it calls its modifier keys (`⌘ ⌃ ⌥ ⇧` on a Mac, `Win Ctrl Alt Shift` on Windows), only
to clients of 0.4 or later. Clients label their key row with them; without the message they assume
Windows names.

## Touch gestures (0.5)
Once the session's video is set up, a host sends `TouchGestures { native }`
to clients of 0.5 or later, and again when the session gets or loses its picture later (another
display chosen, or the main display freed by another tablet). With `native: true` (the host injects real touch where the fingers are:
Windows, Linux with uinput or a portal that granted touch) the client sends every two-finger gesture
as `Touch` frames, from the moment the fingers have moved a few millimetres, without deciding between
scrolling and zooming: the computer's apps pan, zoom and rotate as on a touchscreen (maps pan, Krita
moves its canvas). Otherwise (macOS, pen-only sessions, older hosts) the client tells the two apart:
`Scroll` for fingers moving together, pinch `Touch` frames for fingers spreading.
With `native: true` a client may also send one-finger touches as `Touch` frames, from the moment the
finger lands (its own rule: no pen around, the computer's pen not on another tablet, and the user's
switch, ADR-0018). The format and handshake are
unchanged, so this needs no version bump: frames carry up to `TouchContact::MAX` (5) fingers, each
holding every finger down, with ids that stay the same while a finger is down.

## TCP fallback (ADR-0009)
Same port number as QUIC (a host that picks its own port picks one free for both), TLS 1.3 with the
same certificates, pinning and ALPN. A session is **three TCP connections**, all opened by the
tablet, so pen samples never queue behind video inside one TCP stream:

| Preamble channel byte | Carries |
|---|---|
| `0` control | the control stream, framed as over QUIC |
| `1` video | host → tablet `VideoChunk`s, framed as over QUIC; the host's socket send buffer is 128 KB |
| `2` pen | frames `[kind u8][len u32 BE][body]`: `0` = `PenBatch`, `1` = ping (8-byte sender time), `2` = pong (echo) |

Each connection starts, after the TLS handshake, with a 17-byte preamble: the channel byte and a
16-byte random session token chosen by the tablet. The host groups the three connections by
(client certificate fingerprint, token); a group that isn't complete within 5 s is dropped. Both
sides ping on the pen connection every second; the round trip comes from the pongs, and 5 s of
silence ends the session (QUIC's idle timeout). Unknown pen frame kinds are skipped.

The tablet tries `127.0.0.1` over TCP first (a computer reached through `adb reverse`; nothing
listening there fails at once), then each address from the QR code with QUIC, adding TCP if QUIC
hasn't connected within 500 ms. The host reports a tablet on its loopback as `TransportKind::Usb`.

**iPad over USB (`usbmuxd`):** `usbmuxd` (built into macOS; Apple's "Apple Devices" app on Windows; the
`usbmuxd` package on Linux) only lets the computer open connections *to* the device. While the iPad
app waits for a USB session it listens on TCP port 27840 on its loopback. The host lists the devices
on the USB cable every second (`ListDevices`), opens three connections to that port (`Connect`) and
relays each into its own TLS listener on `127.0.0.1`. The tablet takes the TLS client role on the
connections it accepted and sends the usual preambles, the first connection becoming control, then
video, then pen; nothing else changes, and the host reports the session as `TransportKind::Usb`. A
device whose app isn't listening refuses the connection, and the host tries again a second later. An
iPad app that waits for another computer refuses this host's certificate with the TLS alert
`access_denied`; the relay only sees its connections close, so the host's listener keeps why a
handshake failed by the relay's address for 30 s, and the host logs it once per episode.

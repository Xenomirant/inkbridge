# ADR-0010: Client behaviour lives in the shared core; apps keep UI, video and raw input

- Status: Accepted
- Date: 2026-12-04

## Context
With an Android and an iPad client, the same behaviour existed twice, in Kotlin and Swift: mapping
the pen into the picture, the pen's touching/hovering/away states and their timing, telling a
two-finger scroll from a pinch, reconnecting, waiting for a computer on the USB cable, moving a
session onto the cable, and the paired-computer list with its expiry. The core's interface also had
one constructor per transport (`connect`, `acceptUsb`, `acceptUsbmux`), so every app had to know the
transports. Each new client (another tablet OS, a phone) would have repeated all of it, and the two
copies had already drifted (out-of-range delay 60 ms on Android, 150 ms on iPad).

## Decision
- `Client` (core, `ib-ffi/src/client.rs`) owns the tablet's identity and paired computers (files in
  the app's data folder; the key owner-only) and connecting: `connect` races the network (QUIC, TCP,
  `adb reverse`) against the platform's USB link (tethering on Android, `usbmuxd` on iPad), the first
  link to connect is used and only it does the handshake; `wait_usb` for a computer on the cable;
  `better_session` reconnects a dropped session and moves a network one onto the cable.
- `PenInput` (core, `ib-ffi/src/pen.rs`) takes raw pen and finger events in view coordinates and
  device tilt (Android's polar or Apple's altitude/azimuth); it maps into the picture area, sends
  reliable transitions, times "away", and classifies scroll versus pinch.
- Apps keep only what is platform-bound: the UI, the video surface and decoder, reading input
  events (with any device-specific pressure curve), and platform extras such as Android's
  hand-based tilt direction or the zoomable view.
- The old per-transport constructors stay until both apps have moved, then go.

## Consequences
- + A new client is UI + video + raw input; behaviour is tested once, in Rust.
- + Both apps behave the same, and fixes reach both.
- − More of the app's state crosses the FFI boundary (UniFFI objects with internal locking).
- − Existing installs must hand their identity and paired computers to the core once
  (`import_identity`, `import_host`) so computers don't need pairing again.

# Status (updated 2026-12-10)

Where the project stands against the milestones in `docs/plan.md`. Update this file when a milestone
moves or an open issue is found or fixed.

## Done
- **M0 Foundations:** workspace, protocol, geometry, clock, backend traits with fakes, CI, licences, ADRs 0001–0007.
- **Tests from the plan's engineering practices (2026-12-08):** the end-to-end loopback test (fake
  screen → openh264 → QUIC on loopback → a tablet that decodes every chunk with its own decoder, and
  its pen sample at a fake pen sink, `ib-host/src/server.rs`); the encoder fallback with fake
  encoders (one that can't be made, one that fails mid-stream, `ib-host/src/video.rs`); golden wire
  bytes for every kind of message (`ib-protocol/tests/golden.rs`, see `docs/protocol.md`). Not yet:
  `cargo-fuzz` and criterion benchmarks.
- **M1 Pen over Wi-Fi (Android → Windows):** QUIC transport with QR pairing and pinned identities;
  Windows pen injection (synthetic pointer device: pressure, tilt, eraser, barrel button); Android app
  with QR pairing and full-rate stylus capture. Verified in a browser pen test page (`tools/pen-test`).
- **M2 Screen streaming (Windows):** WGC capture, zero-copy Media Foundation H.264 (hardware), openh264
  fallback, adaptive bitrate, per-stage latency telemetry on the tablet, front-buffered local ink with
  motion prediction, touchpad-style two-finger scrolling, native touch gestures, portrait/landscape,
  zoomable view (View toggle button).
- **Encoder in the stats line (protocol 0.9, 2026-12-09):** the host tells the tablet which video
  encoder its picture comes from (`Encoder`), and the tablet's stats line names it only when the
  host fell back from the encoder it meant to use (the one chosen with `--encoder` or in Advanced,
  or else the first it tries): "software encoder" or "encoder: <name>", so a smaller, slower picture
  has a visible reason. A chosen CPU encoder shows nothing. Checked live on Android on 2026-12-09
  (a combined test build with the fallback forced). The iPad change is built in CI but not yet run on
  an iPad.
- **M3 USB (Windows):** Android USB tethering (RNDIS); the computer dials the tablet over the USB link;
  optional `--fix-usb-routing` keeps internet traffic off the tablet.

## In progress — M3 Linux host
Implemented and unit-tested (see `docs/linux.md`):
- X11 capture (x11rb) and uinput pressure pen (opt-in `--setup-uinput`).
- Wayland: portal screen sharing + PipeWire capture, portal pointer fallback (no pressure).
- VA-API H.264 encoder (own bindgen bindings, own SPS/PPS writer). Verified on the RTX 5060 via
  Mesa d3d12 in WSL only.
- `inkbridge-host --self-test` and the live-USB kit (`tools/linux-validation`).

**Validation on a real desktop (2026-11-20, live-USB Ubuntu 26.04.1, GNOME Wayland, TB331FC over
USB tethering):**
- VA-API on the Intel iGPU (`iHD` 26.1.2, High profile): self-test passes, 1920x1080 encode median
  6.1 ms (p95 8.1 ms); real screen frames median 9.7 ms. The RTX runs nouveau there and is skipped.
- Portal screen sharing + PipeWire: 2560x1440 stream, colours correct.
- No-setup portal pointer: the user confirmed the picture, hover and touch-to-click/drag work.
- Two-finger scroll works (Terminal, Firefox); pinch-zoom works in apps through the portal touchscreen.
  Found and fixed on the way: a second portal request hung (ashpd's cached D-Bus connection outlived
  its runtime), scroll gestures never ended, and pinches were dropped (no touch in the portal backend).
- uinput pen after `--setup-uinput` (worked through `pkexec` without a password in the live
  session): pressure and hover work in Xournal++; pinch-zoom works through a second virtual device,
  a multitouch touchscreen ("Inkbridge Touch").
- Known issues (evidence in `docs/validation/2026-11-20-linux-live-usb/`):
  - **Tilt has no direction on the TB331FC.** The pen hardware reports both axes (±60°) and Android's
    input reader computes the direction (`dumpsys input`, Last Cooked Touch: orientation sweeps
    −π..π), but every MotionEvent the app gets has AXIS_ORIENTATION = 0 (2026-11-21, 3040 events,
    `adb shell setprop log.tag.InkbridgePen DEBUG`). The loss is between the input reader and the
    app's window, so in Android/ZUI; an app can't get it back. The tilt angle is right; since 2026-11-21
    the direction comes from the drawing hand (asked at the first start, changed on the home
    screen): the pen top towards that side and the user. A tablet that reports any direction is
    trusted from then on (`TiltDirection`).
  - ~~The pen button doesn't reach the computer~~: fixed 2026-11-21 (`BUTTON_STYLUS_SECONDARY`),
    checked with the Tab Pen Plus on the Windows host.
  - ~~A session that starts over Wi-Fi stays there when USB tethering comes up~~ (2026-11-21): during
    a Wi-Fi session the host dials that tablet over a tethering link every 3 s and hands the
    connection to the accept loop, which ends the Wi-Fi session; the pad keeps a USB listener open
    meanwhile (`PadActivity.watchUsb`) and carries on over the cable. Listeners take turns on the
    port (`UsbLink.listening`), and a reconnect started by the closing Wi-Fi session stands down.
    Covered by `a_wifi_session_moves_to_the_usb_cable`. Checked on Windows with the TB331FC: Wi-Fi
    session, then USB tethering on: moved to the cable 13 s later (the tethering link takes a few
    seconds to come up), the new session running 55 ms after the dial.
- `--adb` works: `adb reverse` set up by itself, the tablet connects over the cable (TCP), 36 ms.
- VA-API hardware test (`cargo test -p ib-encode --features vaapi -- --ignored`) passes on the iGPU.
- Keyboard from the tablet with the uinput option: a third virtual device ("Inkbridge Keyboard").
  Keys and shortcuts work on any layout (letters at their US key, as on macOS); text covers the
  US layout's characters, others are skipped (Linux injects keys, not characters).
- The keyboard also works on the no-setup portal path (the RemoteDesktop keyboard, same mapping).
  `--remove-uinput-setup` left the user's access on `/dev/uinput` until a reboot; it now clears it.
- **Extra screen on GNOME (2026-11-21):** the portal's virtual monitor (no driver, no private API),
  1920x1088 for the TB331FC (its decoder's limit). With uinput: pen with pressure, touch and keys on
  it, checked with Xournal++. Without uinput only taps and keys work there: xdg-desktop-portal
  rejects absolute positions on virtual streams (upstream #2077/#2078, see `docs/linux.md`).
- Still to do: the desktop app; latency on the extra screen; the no-setup pointer there (a
  relative-motion workaround, or wait for the portal fix). The picture in portrait
  is upscaled (900x1440 of the monitor onto 1200x1920); the extra screen will fix it.

## In progress — M4 macOS host
Implemented on the MacBook (Apple silicon, macOS 27), tested with the TB331FC over Wi-Fi:
- **Pen:** CGEvent tablet-point events with proximity (`ib-inject/src/macos.rs`). Works with the real
  pen. Pressure and tilt reported working by the user (2026-11-20) in Krita, Rnote, Inkscape and
  Blender; the other apps (Freeform, Notes, Preview, OneNote) are not recorded yet. The eraser and
  barrel button depend on the pen: the tested one has no eraser end.
- **Pinch to zoom:** a pinch reaches apps as Ctrl + scroll (`ib-inject/src/pinch.rs`), which zooms
  in Krita, Inkscape, Rnote, GIMP and most cross-platform apps. Apps that zoom only on a real pinch
  (Preview, Safari, Maps) don't: macOS has no public way to post a zoom gesture, and a synthesized
  one (undocumented `CGEvent` fields) was taken out on 2026-11-20 as it can break with any release.
  If macOS's own screen zoom is set to "Use scroll gesture with modifier keys" with Control, it
  zooms the whole screen instead. Control is pressed and released as a key around the pinch's
  scrolls (2026-12-10): with only each scroll flagged, Inkscape took Control as held after a pinch
  from the iPad and zoomed on every later two-finger scroll, until Control was pressed on the Mac.
  Checked live the same day with the iPad on USB: after a pinch in Inkscape, two fingers scroll again.
- **Capture:** ScreenCaptureKit (`ib-capture/src/macos.rs`), main display only. CPU frames (BGRA) for
  the software encoder, GPU pixel buffers (NV12) for VideoToolbox. The system scales frames to the
  encoder's size.
- **Encoder:** VideoToolbox H.264 (`ib-encode/src/videotoolbox.rs`): low-latency rate control, one
  reference frame, Main profile, AVCC converted to Annex B with SPS/PPS on every keyframe. Falls back
  to CPU capture + openh264 when no hardware encoder is available.
  Encode time for the full 3420x2214 screen at 1680x1088: about 6 ms (median) against 55 ms with
  openh264. Output verified with an independent decoder (`mac_pipeline_probe`).
  On the tablet over campus Wi-Fi: about 34 ms capture-to-screen (median) at 45-58 fps while the
  screen moves, against 258 ms with openh264. Of that, encode with capture wait is 12 ms, network
  5 ms, the tablet's decoder 15 ms. The p95 (40-150 ms) follows the Wi-Fi.
- **Tablet decoder:** the app picks a decoder with the low-latency feature, runs it at full operating
  rate and asks Qualcomm decoders for output in decode order. On the TB331FC this cut the time a
  frame spends in the decoder from about 60 ms to 15 ms. It also holds a low-latency Wi-Fi lock while
  the pad is shown. `adb logcat -s Inkbridge:D InkbridgeVideo:D` prints the overlay figures and decode
  times.
  Some decoders refuse one of these latency keys and fail to start (a Samsung Tab S9 FE+ refuses the
  operating rate with NO_MEMORY, reported by a contributor). The app then drops one key at a time
  (operating rate, then the Qualcomm keys, then low latency). When the same decoder needs the same
  plainer format twice in a row, later starts begin with it. A warning under the `InkbridgeVideo`
  tag names the decoder and the format whenever it starts without the full tuning, and another
  when the decoder is software-only. If no format starts, the pad says so and retries after 0.5-4 s.
  Not yet checked on a device that refuses a key.
- **Choosing a display:** from the tablet, the "Screen" button (shown when the computer has more
  than one display) lists them and switches live: the host restarts capture on the chosen display,
  moves the pen there and sends the new region. On the host, `--list-displays` numbers the displays
  and `--display N` starts on one. macOS and Windows (monitors numbered as Windows numbers them,
  `\\.\DISPLAYn`; the pen is offset by the monitor's desktop position); Linux offers the main
  display. Windows is checked with one monitor only (the PC has one).
  Regions stay relative to the shown display; the pen sink adds its origin. Protocol 0.2 adds
  `Displays` and `SelectDisplay`; the host sends the list only to apps that speak 0.2, because older
  ones stop reading at an unknown message. Checked: the host against two real displays (ignored
  test `the_tablet_switches_displays`), and on the tablet `--display 2`, the "Screen" button
  (a switch takes 120-180 ms) and the pen on the second display.
- **The tablet as an extra screen:** in the tablet's Screen menu, or `--extend` on the host. The
  host adds a virtual display (`CGVirtualDisplay`, a private API: ADR-0008), captures it and puts
  the pen on it. It follows the tablet's rotation, and stays 15 s after a session ends so the
  same tablet reconnecting keeps the windows in place. Two kinds, because the TB331FC's decoders
  stop at 1920x1088 while its screen is 1920x1200:
  - "fill the tablet": the display has the tablet's shape (2560x1600, 1280x800 points at 2x). The
    picture is 1740x1088, stretched by 10 % on the tablet, so text is soft.
  - "sharpest picture (thin bars)" (`--extend --sharp`): the display is exactly what the decoder
    takes (1920x1088, 960x544 points at 2x). Nothing is scaled on either side.
  Measured with a text pattern on the tablet: 9 pt text and one-pixel bars are clearly sharper
  pixel for pixel.
  **Size steps** (2026-11-20): while the tablet is an extra screen, its Screen menu offers
  "larger text" and "more space", six steps from 2 to 1 tablet pixels per point
  (`ib_capture::SIZE_STEPS`), each drawn at 2x and scaled into the picture as a Mac scales its own
  Retina screen. The sharp kind starts pixel for pixel (960x544 points), which is too small for
  apps like Krita (its dialogs didn't fit, buttons looked huge); the fill kind starts at 1.5. The
  display offers only the chosen mode: macOS keeps the current mode when the list changes, so the
  size is chosen on the tablet, not in System Settings. Checked with both ignored tests. About 32-40 ms capture-to-screen over Wi-Fi in both. Checked with the ignored
  tests `an_extra_display_appears_and_goes_away` and `the_tablet_becomes_an_extra_screen`, and on
  the tablet. On 2026-11-20 the user drew on it in several apps (Krita, Rnote) and reports it working.
- **USB:** the TB331FC tethers RNDIS-only, which macOS doesn't support, so the Mac uses `--adb`
  (or "USB without tethering" in the desktop app): `adb reverse` and the TCP fallback. Checked on
  2026-11-20 with the desktop app: the tablet connects over the cable by itself (`transport=Usb`,
  TCP), 33-35 ms capture-to-screen with p95 44-53 ms at 38-50 fps (over campus Wi-Fi the p95 was
  105-221 ms). After the app was reinstalled the pad came back and reconnected over USB alone.
- **Desktop app:** builds and runs on the Mac (menu bar, its host listening, adb on from the
  settings); the user reports it working on 2026-11-20, together with typing from the tablet.
- **Keyboard from the tablet:** CGEvent key events (`ib-inject/src/macos_keys.rs`), same
  Accessibility permission as the pen. Text as characters (any language); keys and shortcuts by key
  code, a shortcut letter at its US-layout key (macOS matches Command shortcuts through a Latin
  layout, also while Cyrillic is active; on AZERTY and similar the letter lands on the US position).
  The Win key of the tablet's row is Command; alone it opens Spotlight. The row shows ⌘ ⌃ ⌥ ⇧
  (protocol 0.4 `KeyNames`). Checked with the ignored test `keys_reach_an_app`, which types into a
  helper app (`ib-inject/tests/key_receiver.swift`) through `CGEventPostToPid`, never into the
  focused app.
- **Still screen:** capture delivers nothing while the screen is still, so the pipeline encodes the
  last frame four more times (50 ms apart) to let it get sharp.
- **Full screen:** the pad draws under the system bars and under Lenovo's three-dots window bar
  (drawing area 1920x1200 instead of 1920x1141). The bar itself is the tablet's own (system setting
  `enable_temp_zuifreeformbar`); an app can't remove it.
- **App look:** one dark palette (`Ui.kt`). Home: paired computers as cards with when they were
  last used. Pad: two small glass bars (tools left, status right) that fade while the pen draws;
  the status shows computer, link and latency, and every figure after a tap. With the sharp extra
  screen the bars sit in the black strip above the picture.
- **Permissions:** asked when needed, with an explanation: Accessibility at the first pen touch. The
  app on macOS 15.2+ captures the display chosen in the system picker and needs no Screen
  Recording (ADR-0020); the terminal host, older macOS and the Advanced option ask for Screen
  Recording when a tablet first connects.
- **Bindings:** the `objc2` crate family (generated from Apple's headers) for all three backends.
- **Decoder limit:** the tablet reports what its hardware decoder can take (TB331FC: 1920x1088, either
  orientation) and the host keeps the picture within it.
- **App:** keeps a list of paired computers (dropped after 90 days without use). Debug builds share one
  signing key (`apps/android/app/debug.keystore`) so every machine can update the installed app.

Building the Android app on the Mac: JDK 17, Android command-line tools, NDK and `cargo-ndk`, then
`./gradlew assembleDebug` in `apps/android` with `JAVA_HOME`, `ANDROID_HOME` and `ANDROID_NDK_HOME` set.

Still to do for M4:
- Permission onboarding UI, notarised bundle (M6), iPad client.

## Done since the Mac work (Windows PC)
- **Pairings expire on the host too:** `paired-devices.txt` records each tablet's last connection; a
  tablet unused for 90 days is dropped and needs the QR code again (as the app forgets computers).
  `--list-paired` lists them, `--forget N|all` unpairs.
- **TCP fallback (ADR-0009):** where UDP is blocked or only TCP is carried, a session runs over three
  TLS/TCP connections (control, video, pen) on the same port. The tablet tries QUIC first and adds
  TCP after 500 ms. `--adb` (Advanced) keeps `adb reverse` set up for tablets on a USB cable with USB
  debugging; the app tries the loopback first, so it connects through the cable by itself, also on
  macOS. Checked by tests (QUIC black-holed, whole host sessions over TCP); on the tablet: see below.
- **Choosing a display on Windows:** as on macOS (above).
- **Checked on the tablet (Windows, adb over USB):** pairing and a session over the TCP fallback through
  `adb reverse`; the pad shows "USB".
- **Keyboard from the tablet (protocol 0.3, Windows host):** a "Keys" button on the pad opens
  Android's keyboard (any language) and a row of extra keys: Esc, Tab, Win (tap: Start; hold: keep
  it pressed for Win+key), Ctrl/Alt/Shift (stay pressed for the next key), arrows, Del, Enter. A
  hardware keyboard on the tablet works too. macOS since 2026-11-20 (below); Linux with the uinput
  option and on the no-setup portal path since 2026-11-21 (keys, shortcuts and US-layout text).
- **The tablet as an extra screen on Windows (Advanced, one admin prompt):**
  `--install-virtual-display` installs the third-party Virtual Display Driver (MIT, signed by SignPath
  Foundation; pinned release and SHA-256, signature checked), rendering on the GPU of the main
  monitor, with the common tablet shapes; `--remove-virtual-display` undoes it. The driver has two
  monitors since 2026-12-08, one per tablet that is an extra screen at the same time (a count of 0
  is invalid to it). The host **attaches** one that no other extra screen holds to the desktop with
  the tablet's shape while the tablet is an extra screen and **detaches** only that one otherwise.
  Windows may put a monitor on the desktop by itself (one that arrives after a reload or an
  install), so the host keeps track of the monitors its extra screens hold and takes the others off
  the desktop: before it places one, for 2 s after a reload or an install (the log says when they
  came), at start-up, and with `--detach-virtual-display` by hand. Adding a new shape needs
  `RELOAD_DRIVER`, and this driver version's process crashes and is restarted by Windows then
  (Windows allows a few restarts in a while), so the common shapes and their turns are written at
  install, and a new shape is added with its turn. A reload takes all monitors away for a moment, so
  the host reloads only while no other tablet's extra screen holds a monitor (otherwise a new shape
  fails with a message until the other one closes). An install by an older version has one monitor:
  the first extra screen raises it to two with one reload, which Windows logs once as a crash of a
  user-mode driver, and the host's log says so. If that reload can't happen, the host goes on with
  one monitor. If Windows lists fewer monitors than the settings have, the host reloads once per
  count (it notes the count next to the settings), not at every start. Note: the driver's pipe
  accepts commands from any local program. Checked: install on the PC, the ignored test
  `a_virtual_monitor_appears_and_goes_away` (no crash), and on the tablet over USB: the sharp extra
  screen (1920x1088) with the pen, 30 ms screen latency. x64 only. Windows display scaling for the
  monitor is Windows' default (change it in Settings > Display; Windows remembers it).
- **Security:** a pairing code works for 5 minutes after it is shown (and once). The host's private
  key file is owner-only on macOS/Linux (tightened on load for older installs).

## In progress — desktop app (tray / menu bar)
`apps/desktop` (Tauri 2, its own Cargo workspace; built in CI on all three OSes). Runs the same
`ib_host::service::Service` as `inkbridge-host`, in the tray (Windows, Linux) or menu bar (macOS):
- Tray icon (blue while a tablet is connected), tooltip and menu with the status, "Open Inkbridge",
  "Pair a tablet…", "Quit". Closing the window keeps it running; a second start shows the window.
- Window: status (tablet, USB/Wi-Fi, QUIC/TCP, round trip), pairing with the QR code (opens by
  itself on first start), paired tablets (most recent first, older duplicates marked) with Forget,
  "Start with this computer" (autostart plugin), and Advanced: USB through adb, the Windows extra
  screen driver (install/remove), the USB routing fix. Notifications when a tablet connects or pairs.
- Settings in `settings.json`, the log in `inkbridge.log` (both in the host's config folder).
- Icons from `apps/desktop/icons/render.py` (the Android icon's geometry, no image library).
Checked on Windows: start, window, pairing list, resizing.
- 2026-12-10 (plan step 7): each connected tablet's line says the display it shows and whether its
  keyboard types here (`TabletStatus::display`/`keyboard`, also in `--status` and its JSON); a
  "Getting started" card (install the app, connect, pair, draw) shows until a tablet is paired;
  while pairing, a note when the firewall keeps tablets out (ADR-0017).
To do: installers (M6), macOS and Linux runs, the encoder/GPU in the window (after #12, which
makes the host report the encoder it uses).

## The computer dials the tablet (ADR-0017, 2026-12-09)
On the campus network the PC's firewall blocks incoming connections (silent Block rules for the
installed programs on a domain network), so the tablet couldn't reach the host over Wi-Fi. Now
the computer dials the tablet: at the addresses each paired tablet reports in its sessions
(protocol 0.8), and, for a first pairing or a changed address, at a short code the tablet shows
after 3 s without an answer, typed in the app's pairing section or with `--tablet-code`. The QR
scanner on Android and the iPad got a frame to aim into.
- Checked on the PC with the TB331FC, firewall blocking: paired over Wi-Fi with the typed code
  (the host's dial took 180 ms), then a tap connected without a code in about a second, and after
  a host restart the tablet came back by itself.
- To do: discovery (mDNS with a keyed tag) for a changed address on a flat network, the iPad on
  the device, and the security review (ADR-0017).

## Headless host and agent setup (ADR-0016, 2026-12-09)
One host per user, whoever runs it (the app, a terminal, the background host), with a local
control endpoint (`ib_host::control`: a named pipe on Windows, a Unix socket elsewhere; binding it
is the single-instance check). `inkbridge-host` gained `--background`, `--start`, `--stop`,
`--restart`, `--reload`, `--status`, `--pair [--no-wait]` through the running host,
`--settings`/`--set KEY=VALUE` (the shared `settings.json`, `ib_host::settings`),
`--install-service`/`--remove-service` (`ib_host::autostart`: HKCU Run key, LaunchAgent, systemd user
unit or XDG autostart) and `--json` on all of them; documented exit codes; `inkbridge-hostw.exe`
(Windows, no console). The desktop app shares the settings and log, serves the endpoint and takes
over from a background host. Guide: `docs/agents.md`.
- Checked on Windows (2026-12-09): install-service (Run key, `inkbridge-hostw --background`, no
  window), status/pair/set/reload/stop through it, a second background host leaving, an iPad
  connecting to the background host. Found and fixed there: the background host inherited the
  caller's output pipe (a shell capturing `--start` waited forever), and a restart for new
  settings moved the host to another port (stopping now waits until the port is free).
- Checked on Linux (WSL, fake pen): the same commands against a terminal and a background host.
- To check: the LaunchAgent on the Mac, the systemd unit on a Linux desktop, the app taking over
  on macOS/Linux.

## In progress — iPad client (M4)
`apps/ios` (Swift, XcodeGen project; the Rust core as an XCFramework, `apps/ios/build-core.sh`).
Tested with an iPad Air 11-inch (M3), free Apple ID provisioning, macOS host:
- Pairing by QR (VisionKit scanner) or a pasted code; paired over Wi-Fi on 2026-12-04. Connecting
  tries Wi-Fi and the USB cable at once, the cable preferred once the computer has dialled it there.
- Video: H.264 through `AVSampleBufferDisplayLayer` with "display immediately"; the core splits
  frames for VideoToolbox (`avcFrame`). **19 ms** capture-to-screen over home Wi-Fi in the first
  session.
- Apple Pencil: coalesced touches, pressure, tilt from altitude/azimuth (`pencilTilt`), Pencil
  Pro roll, hover. Two-finger scroll, pinch frames, the display menu, keyboard with the key row.
- USB: the host dials the app through `usbmuxd` (`ib-host/src/usbmux.rs`). Checked with the Mac
  host on 2026-12-10, also through a USB-C hub that drives a monitor: the session started 1 s after
  the host did, and the Pencil drew with pressure, beside the TB331FC on adb (two real tablets at
  once). Reconnecting after a dropped session stalled; see "The iPad on USB after a dropped
  session" below.
- To check: first-connection delay (iPadOS asks for local-network access on the first
  connection), rotation.
- Unit tests: `apps/ios/InkbridgeTests` (an XcodeGen target) cover the app's pure parts (the home
  and pad texts, pressure, ink width, what typed text becomes). `apps/ios/test.sh` runs them in an
  iPad simulator, locally and in CI.

## Shared client core (ADR-0010, 2026-12-04)
Both tablet apps now use the core's `Client` (identity, paired computers, connecting by any link,
waiting for USB, reconnecting, moving onto the cable) and `PenInput` (picture area, tilt
conventions, pen states and transitions, scroll versus pinch). The apps keep UI, video, raw input
reading and platform extras (Android's hand-based tilt direction, its zoomable view, local ink).
Android: 2,277 → 2,004 lines; iPad: 1,237 → 1,030. Existing identities and paired computers are
imported once. Checked on the iPad (reconnected over USB without pairing again); the Android app
builds and passes its tests but hasn't run on the tablet since.

## Host backends by capability (ADR-0011, 2026-12-04)
Input backends report what they have (`pointer()`, `keys()`) instead of a twelve-method trait;
display choice and the extra screen are one model (`crate::displays`) over per-OS backends, tested
with a fake (`platform.rs` 841 → 469 lines); tethering, `usbmuxd` and adb are cable links driven by
one loop that decides whom to reach. Checked on the Mac: the real extra-screen test and the iPad over
USB; Linux and Windows through CI.

## Touch gestures and the ink trail (2026-12-07, Windows PC, iPad)
First session iPad → Windows host (Wi-Fi, NVENC, reconnects by itself after a host restart). Two
findings, fixed in the shared layers (protocol 0.5, the core, the backends), not per app:
- **Two-finger moves zoomed maps and didn't move Krita's canvas:** they reached Windows as mouse-wheel
  events, which web maps take as zoom and Krita doesn't pan with. Backends now say whether they inject
  real touch (`PointerSink::native_touch`: Windows, Linux uinput, a portal that granted touch; not
  macOS), the host tells the tablet (`TouchGestures`), and the core then sends every two-finger
  gesture as touch: the computer pans, zooms and rotates as on a touchscreen, all at once, with no
  scroll-or-zoom lock after the first 4 mm. macOS and pen-only sessions keep scroll and pinch.
  One finger still does nothing (palm rejection), as in Sidecar and Astropad.
- **The grey local ink stayed 700 ms after a stroke:** it is now a trail in the core (`InkTrail`):
  each piece stays for the measured latency (screen + network, 30-200 ms) and fades in 40 ms, also
  while the pen is still down. Both apps only draw what the core returns. An "Ink" switch on the pad
  turns it off (kept by the core's `Client` in `settings.json`, the same on both apps).
- **Two-finger pans shook the picture (2026-12-09, TB331FC):** the fingers' spread wobbles while
  they move together (206-301 px in one pan, 140 changes of direction, host log), and with real
  touch the computer zooms and turns with every wobble. A pan now holds the spread and angle the
  fingers landed with and moves only their midpoint (`Pad::held`), until they spread by 12 mm or
  turn by 20°: then it is free (pinch, rotate). Checked on the TB331FC: pans keep one spread,
  pinches zoom. The host logs each gesture's frame rate and longest gap (`touch gesture`, debug)
  and every injected finger with `RUST_LOG=ib_host::touch_frames=trace`: frames arrive at about
  90 Hz, so the network wasn't the cause.
To check on devices: the iPad app (needs a build on the Mac) with the Windows host: map panning in
Firefox, Krita canvas, pinch, the trail.

## Two tablets on one computer (ADR-0013, 2026-12-08)
Protocol 0.6: the tablet whose user taps the computer (or scans its code) takes it over from the
tablet in session, which is told by whom ("Taken over by iPad."). Connections an app makes on its
own (home-screen USB watch, reconnects, moving onto the cable) hear "In use by Pad." at once instead
of waiting, so the tablet that lost the computer doesn't take it back. Apps before 0.6 get Busy
unless they pair. While a session runs the cable links dial the other tablets every 3 s, so an iPad
on `usbmuxd` can take over too. The core's errors are now plain sentences (unreachable names every
address tried) on both apps, and VPN and tunnel addresses go last in the pairing code.
The tablet that lost the computer goes back to its home screen, which shows the core's line
(`Session.takenOverNotice()`, "iPad is using Desk PC now."); the apps no longer word or parse it.
Its keeper stops there, so it doesn't fight for the computer:
- Over Wi-Fi it stays on the home screen until its user taps the computer, also after the other
  tablet leaves.
- On a cable it waits on the home screen for the computer to dial it. While the other tablet is in
  session that wait hears "In use by …" and gives up, so it doesn't take the computer back by
  itself. Once the computer is free again, it dials this tablet as any paired tablet on the cable,
  and the session starts without a tap (as it would on a fresh start).
- The Android app doesn't reopen the pad at the next start. If Android stopped the app while its
  pad was in the background, the next start brings the pad back with `Client.reconnect`, which
  never takes over: while another tablet is in session it fails with "In use by …" and the app
  gives the pad up. Cancel while it is coming back gives it up too. Only a tap
  (`Client.connect`) takes over.
- A pad the user leaves (Back or Cancel on Android, Computers or Cancel on the iPad) pauses the
  cable (`Client.pauseCable`): the home screen's cable wait connects nothing by itself until the
  user taps a computer, so the computer dialling the cable doesn't open the pad again at once
  (which it did as soon as "Several tablets at once" left room). The home screen says "Tap a
  computer to connect again." The pause lasts while the app runs. A take-over doesn't pause it.
- On Android the take-over line goes after 5 minutes (it may no longer be true by then) or at the
  next connection; a failed connection's reason ("In use by Pad.") stays until the next connection.
  The iPad keeps either line until the next connection.
- On the iPad the take-over can arrive while the app is in the background: it goes to the home
  screen then, and waits for the cable only once it is back in the foreground.
Tested on loopback with fake tablets only. To do: two real tablets. Using both connected tablets at
once (each with its own pen and picture) is what the user wants where possible: the next design
step (see ADR-0013, Consequences).

Several tablets (ADR-0014), step 1 done: the host decides who gets a session in one function,
`admit` (`ib-host/src/server/admission.rs`), with a limit of one session, so nothing changes yet.
With a higher limit, a tablet whose user asks takes the place of the session whose pen was used
longest ago (the oldest session on a tie), and connections an app makes on its own are refused as
today. Pen use isn't tracked yet: with one session there is nothing to choose.

Step 2 done: a pen arbiter in the one pen thread (`ib-host/src/pen_thread.rs`, rules in
`docs/architecture.md` §5.5). Every input carries its session, each session keeps its own pen
stream, region, display, touch mapping and scrolling, and only the session holding the pen reaches
the sink. The host still runs one session, which takes the free pen with its first input, so nothing
changes yet. Tested with two simulated tablets (clocks hours apart, contact taking the pen from a
hovering tablet, strokes never taken over, one tablet leaving during the other's stroke, fingers
waiting for the stroke). The pen thread's own time per pen batch stays at about 45 ns in release on
the MacBook (`time_per_pen_batch`, an ignored timing test). Step 4 tells admission when each
session's pen last touched.

Step 3 done: display state per tablet (`ib-host/src/displays.rs`, ADR-0014 decision 3). The display
model keeps, per tablet fingerprint, the display it shows, its extra-screen kind and size step, and
its own 15 s extra-screen grace (only the same tablet coming back keeps the extra screen). A tablet
starts on the display it showed last, also after a restart: the host writes it to `displays.txt` in
the config folder, next to `paired-devices.txt`. If that display is gone, or another tablet in
session shows it, the tablet shows the main display. `--display` and `--extend` on the command line
win over what tablets showed last, `--sharp` only over the kind of extra screen. There is one extra
screen: a tablet that asks for it takes it, and the display model moves the tablet that had it to
the main display (it is not closed). Its running session follows only in step 4, which can't happen
yet with one session at a time. Another tablet's extra screen is not in a tablet's display menu. A
session ends in the display model also when the host stops and aborts it, so a host restarted in
the same process (the desktop app) counts no tablet as still in session. Capture (`platform::mac_source`, `windows_source`,
`capture_source`) and `VideoPipeline::start` take the session's display instead of a global choice,
and each session tells the pen thread its display at its start (a sink already there is left alone,
so nothing slow such as GNOME's tablet mapping runs again). With one session nothing changes except
that each tablet starts where it was last. Tested on the fake display backend with two tablets
(their own displays, a taken display, the extra screen moving to the newer request, the grace per
tablet, the file in a temporary folder across a restart, a session cut off by a host stop). Not
checked on real displays yet. Step 4 below makes the session of the tablet whose extra screen was
taken follow.

Step 4 done: several sessions, behind the host setting "Several tablets at once"
(`ServiceOptions::several_tablets` and `max_tablets`, the desktop window's Advanced section and
`settings.json`, `inkbridge-host --several-tablets` / `--max-tablets N`). It is off by default until
step 5 has measured two tablets (decision 7): then the host keeps one session and the take-over of
ADR-0013, as before. On, the limit is 2 unless set.
- The server keeps a session map keyed by fingerprint (`ib-host/src/server.rs`). Each session runs
  on a task of its own, with its own connection, control loop, video pipeline, display choice, pen
  session id, status entry and round trip. What a session waits for (an extra screen appearing,
  capture opening or stopping) runs through `block_in_place`, so it holds up no other session. The pen thread with its arbiter, the display model, the pairing store and the
  cable links are shared. `admit` gets the limit, and each session's last pen contact (one atomic
  store per touching batch, on the network task after the batch went to the pen thread). A tablet
  that answers `InUse` with `TakeOver` replaces the tablet it was told about, if that one still runs.
- `HostStatus::tablets` lists the tablets in session (`tablet()` gives the first). The window lists
  each with its link and round trip, the tray's menu line names each, and each one that connects
  gets a notification.
- While there is room, the cable links dial the paired tablets not in session, and every tablet in
  session over Wi-Fi to move onto the cable. Cables that carry a session are not dialled.
- `SelectDisplay` is resolved against the menu last sent to that session, by the display's id. A
  session that changes the displays, or ends, tells the others (`DisplaysChanged`). The command
  may come while a message from the tablet is half there: reading the control stream keeps what it
  read, so the message is read whole after the command. A session tells the others right after
  the display model changed, before its own capture opens again, and also when taking the extra
  screen failed (the other tablet's screen may be gone by then). The tablet losing the extra
  screen is told as soon as the model took it away: after the reshape, or before the OS makes a
  new one of another kind (GNOME's dialog may wait for the user). The extra screen changes hands
  only once it was reshaped or made for the new tablet. The display model is not locked while the
  OS makes or reshapes the extra screen (GNOME waits for its dialog), so other sessions and the pen
  go on. Of two requests at once the newer one wins, the older one fails and its screen is dropped.
  A host stop also drops a screen still being made. Tested on the fake backend with a create that
  waits. One whose display was taken (its extra
  screen) or is gone moves to the main display, restarts its capture there and sends the new list.
  It is never closed for this. One without a picture tries again (its capture may work now) and
  sets up touch for the picture. Nothing watches for displays plugged in or out:
  an unplugged display is noticed at the next change by another session, or when the tablet
  chooses again.
- Without a hardware encoder, while two software encoders run, the one that started later gets a
  1280×720 pixel budget and 30 fps (decision 6). A pipeline keeps its place when it rebuilds its
  encoder for a new region, and a reduced one goes back to the full size and 60 fps within a second
  once it runs alone. Hardware encoders are not limited.
- Linux on Wayland: every session may show the main display (step 6, below). On X11 each session
  captures on its own.
- Session problems (screen capture, software encoder) are kept per session: the status shows one
  while any session has it, and a session clears only its own, when its capture works again or it
  ends.
- The pen moving between tablets on different displays waits for nothing. A session tells the pen
  thread what its display is (the extra screen, and on Linux its own portal input) when it shows
  it, so hand-over doesn't lock the display model. That lookup doesn't wait while the OS reshapes
  the extra screen for another tablet (seconds on Windows): only a screen with input of its own
  (Linux, whose reshape only compares sizes) is asked for it. On Linux with uinput the extra
  screen has its own pen and touchscreen devices, mapped by GNOME once when a tablet shows it, on
  a thread of its own (`docs/linux.md`). Hand-over switches devices and starts no `gdbus` or `gsettings`. Tested with
  fakes: two tablets taking turns between the main display and the extra screen map once, and a
  slow mapping doesn't hold up the caller. Not checked on a real GNOME desktop yet, nor how long a
  new device takes before GNOME uses it (the first samples on a just-made extra screen may be lost).
Tested on loopback with fake tablets: two tablets in session at once, both with a picture from a
fake screen and both pens injected through the real pen thread in turn; one more tablet whose user
asks takes over the session whose pen touched longest ago, and an automatic connection is told
that tablet's name; the cable wants with room; a menu index outside the list sent; the setting's
defaults; a session whose capture takes long to open while another tablet connects and answers a
Ping; a message that arrives in two parts with a display change in between; on a fake display
model, a choice resolved by id after a display was unplugged, a taken extra screen moving the
other tablet to the main display (also when making the new one fails, and before the taker's
capture opens), and touch following the picture when a tablet without one chooses another display
or tries again after another tablet left; a reduced software encoder full again once alone;
one tablet's capture problem listed while the other has a picture, until its own session ends.
Not checked yet: two real tablets, the taken extra screen on a real Mac (an ignored test,
`a_taken_extra_screen_moves_the_other_tablet`), Windows and Linux hosts with two sessions, and
latency with two pipelines (step 5).

Decision 8 done: an idle tablet streams at a lower frame rate (`ib-host/src/idle.rs`). While
another tablet's pen touched or hovered in the last 3 s, a tablet whose own pen hasn't for 3 s (or
since its session started) gets at most 30 frames a second. Its first touch or hover brings the
full rate back with the next frame, with no timer to wait for. With one session nothing changes.
3 s covers the pauses of drawing on one tablet (the pen leaves range between strokes), and the
tablet the user just left frees the encoder soon after. The pen path only notes the time: after a
batch went to the pen thread, the session's datagram task writes two atomics, and the video thread
reads them before each frame (the same pacing as the reduced software encoder). Capture still
delivers every frame; only encoding and sending are halved. Finger gestures don't count as use.
Tested on fake time (30 fps measured on the frames' encode times, every frame again from the
first hover, a single tablet never held back) and on loopback with two fake tablets. Not checked
on devices yet. The 3 s, the 30 fps and what counts as use (`IDLE_AFTER`, `IDLE_FPS` and
`counts_as_use` in `idle.rs`) are the maintainer's choice (2026-12-08).

Step 8 done (decision 11): protocol 0.7 adds `PenElsewhere`. The pen thread tells each session of a
0.7 tablet whether another session holds the pen, after the input that moved it, and only when that
changes for the session (`ib-host/src/pen_thread.rs`, `Input::WatchPen`). The session sends it to its
tablet. Older apps get nothing and keep drawing their ink. In the core, `Session.penElsewhere()`
follows it and `InkTrail.visible()` is empty meanwhile. The trail keeps its points, so a stroke that
takes the pen back shows its trail about a round trip later, when the computer says so. Until then
the first part of that stroke has no local ink. Both apps also hide the prediction and add "pen on
another tablet" to the status line. The pen thread's time per pen batch stays at 40–58 ns in
release on the MacBook. Tested with simulated tablets in the pen thread (told once per change, the
holder first, after the taking sample is injected, a tablet starting while another holds the pen
told at once), on loopback (two 0.7 tablets told at hand-over, a 0.6 app never), in the core (a fake
computer saying the pen is elsewhere and back), and the apps' rules in unit tests. Not checked yet
on two real tablets. "Elsewhere" means that another tablet holds the pen, not only while its
stroke runs (`tell_where_the_pen_is` in `pen_thread.rs`), as the maintainer chose (2026-12-08).

Step 6 done: the Wayland main display is shared (ADR-0014 decision 9). The portal gives the host
one stream of it. Every session showing the main display reads it through one
`ib_capture::SharedSource` (`ib-capture/src/shared.rs`), which wraps any `ScreenSource`:
- One capture, opened when the first session starts and dropped with the last. It captures the
  rectangle around every session's region, so a session alone gets exactly its own region, as
  before.
- The newest frame is kept behind an `Arc`, with no queue. Each session cuts its own region out of
  it on its own video thread, at its own pace. A session busy encoding misses frames and then gets
  the newest one, and holds up no other.
- No thread of its own: the session that waits for a frame while no other reads pulls it for all.
  A frame passes no extra thread. A session alone takes the frame without a copy: the sharing adds
  about 0.2–0.3 µs per frame on the MacBook (release, `time_per_shared_frame`, an ignored timing
  test). With two, each copies its region: 1.3–1.8 ms per 2560×1440 frame and session on the
  MacBook, to be measured on a Linux host with step 5.
- A session that starts while two others read gets the newest frame at once, also on a still
  screen. One that joins a single session waits for the next change (moving the pen moves the
  cursor, which is drawn into the frames).
- The portal stream itself stays granted for the whole run (it also carries the no-setup pointer).
  While no session shows the main display, PipeWire's thread copies nothing out of it.

X11 is unchanged: each session captures on its own. Tested with fake and pattern screens: two
consumers each get their own region, a consumer alone gets the frames without a copy, a slow
consumer gets the newest frame, a long wait holds up no one, a consumer that moves, the source
closing with the last consumer and opening again, and on loopback two tablets on one shared fake
capture (both get frames, one capture open at a time, closed after both left). Not compiled here
(macOS): the PipeWire and Wayland glue (`ib-capture/src/pipewire.rs`, `ib-host/src/wayland.rs`),
which CI builds. Not checked on a real GNOME desktop yet: run `--self-test` (its capture now goes
through the shared source) and two tablets on the main display.

Step 7, the shared part done (decision 10): an extra screen per tablet in the display model
(`ib-host/src/displays.rs`). Each tablet that asks gets its own, up to as many as the backend can
make at once (`DisplayBackend::max_screens`, 1 by default) and the host serves tablets
(`Displays::set_session_limit`, set from `max_sessions` when the host runs). The backend makes and
reshapes each screen for a `Slot`: a place below `max_screens`, and the tablet's fingerprint, so a
backend can pick a monitor, serial or restore token per screen. A place has one screen at a time:
a new one there is made only once the last one is gone from the OS, also when a grace, a stopped
extra screen or an overtaken request drops it on another thread, and a free place whose last screen
is gone comes first.
Within that number one tablet's screen is never taken by another. Each screen has its own grace,
remembered choice and request: of two requests from the same tablet the newer wins, other tablets'
screens are not touched, and a host stop drops every screen, also one being made. When every
screen is in use, a tablet that asks takes one (that of a tablet not in session first, else that
of the tablet whose pen touched its screen longest ago, as decision 2 orders sessions), and the
tablet that had it is told and moves to the main display, as in step 4. Each session gives the
display model its last pen touch (`InSession::pen_used_by`, the time admission reads), which the
model reads only when a screen is taken.
Listing, `is_extra`, `extra_input_sink`, `extra_capture` and the pen's route work per screen id.
The pen's route (`DisplayRoute::extra_screen`) now gives the screen's place, and the Linux display
sink keeps each extra screen's own portal input, so two extra screens each get their tablet's pen.
macOS makes one per tablet (step 7, macOS part): each `CGVirtualDisplay` has a serial of its own
tablet and kind, taken from the fingerprint (`mac_serial`), so macOS keeps each tablet's
arrangement, and the second one is named "Inkbridge tablet 2". A screen can't be reshaped for
another tablet, as its serial is the old tablet's: the tablet taking it gets a new one, made once
the old one is gone. The old shared serials (1 and 2) are no longer used, so each tablet's first
extra screen after the update starts at macOS's default place. Two screens with no guard against
FB17797423, as the maintainer chose (ADR-0014 decision 10). The ignored test
`each_of_two_virtual_displays_shows_its_own_after_one_comes_back` (`ib-capture`) makes two virtual
displays, removes and adds one again, captures each anew and moves the pointer onto each in turn:
each capture must change only with the pointer on its own display. Not run yet. Tested on the fake backend: two tablets with an extra screen
each, one leaving removes only its own, a new request replaces only the tablet's own (also one in
flight), a new screen waiting for the last one at its place to go, a grace per tablet, a
renumbered screen followed by its own tablet, a host stop with one screen being made, every screen in use (the pen used longest ago losing its screen), the session limit capping the screens, routes per screen
id, a screen that stays its tablet's made anew for the tablet taking it, and the macOS serials; on loopback two tablets as extra screens at once; and the Linux sink with two extra screens.

Step 7 on Windows (2026-12-08): the backend makes two extra screens (`max_screens` 2), one per
monitor of the Virtual Display Driver, which is installed with two monitors. The slot's place picks
a free monitor (its own by number first) and where it goes: the first right of the computer's
monitors, the second left of them. Each touches only the computer's monitors, so one coming, going
or turning never moves the other, as Windows closes gaps in the desktop by moving monitors
(`vdd_settings::place`, ADR-0014 decision 10).
Dropping a screen detaches only its own monitor. The host keeps the monitors its screens hold under
one lock, so two screens made at once can't pick the same monitor, and a monitor Windows put on the
desktop by itself counts as free. If showing a monitor fails, it is detached again. An older
install is moved to two monitors by one reload, as above. The decisions (settings, the free monitor,
the monitors to take off the desktop, the place) are platform-neutral functions in
`ib-capture/src/vdd_settings.rs`, tested on every OS: an older install's settings, a new shape with
its turn, settings already right, one retry per count for monitors that didn't come back, the free
monitor (also one Windows attached), the strays, and the places. Not checked on Windows yet: two
monitors of the driver at once, the migration's reload, and the ignored test
`two_virtual_monitors_live_side_by_side`.

Step 7 on Linux (GNOME) built, not yet compiled or tried on GNOME: an extra screen per tablet, up to
8 (`max_screens`), each a virtual monitor in a portal session of its own, listed as display
`1 + place`. Each tablet has its own restore token file (`ib-host/src/extra_tokens.rs`), so GNOME asks
once per tablet. An older host's one token goes to the first tablet that asks. With uinput each
place has its own pen and touchscreen (`uinput_ids::extra_pair`: `0005`/`0006`, `0007`/`0008`, …),
made on the pen thread when a screen there is first shown (as before), reused by the next screen at
that place, and freed once the pen sink learns the screen is gone (`DisplayRoute::alive`, at the
next display a session describes) or the host exits. The host tells the virtual monitors apart by
the connector each one adds (`gnome::added_virtual`, one monitor added at a time, not during the
dialog), and the mapper thread maps each place's pair onto its monitor and the main pair onto the
primary one, never on the pen thread. A place whose screen is gone is not mapped again. Off GNOME
(no Mutter display config) the host doesn't wait for a connector. The cap of 8, freeing at the next
display change and where the old token goes are the maintainer's choice (ADR-0014 decision 10).
Two virtual-monitor sessions on GNOME 50 are checked after merging, while "Several tablets at once"
stays off by default.
Tested with fakes on every OS: token files per tablet and the old token's hand-over, product ids per
place, routing per screen in the Linux sink (pen and fingers to the place's devices, keys and
scrolling to the main ones), reuse and freeing per place, devices that can't be made, the mapping
plan per place, a gone place left out of it, the connector of a new monitor, and no waiting for one
off GNOME. Not compiled here (CI builds it) and not checked on a real GNOME desktop: two
virtual-monitor sessions at once on GNOME 50, the connector found for each, and two pens mapped to
their own monitors.

## Problems in sight (2026-12-08)
- **Host problems:** `HostStatus::problems` lists what keeps the host from working fully, each with
  its fix (`ib-host/src/problems.rs`): screen capture that can't start or falls back to the test
  picture, the hardware encoder falling back to the CPU, a pen backend that can't be used, the
  Wayland portal, and the macOS Screen Recording and Accessibility permissions. A session's problems
  are its own and clear when it ends (with several tablets, the others' stay), Accessibility's once macOS grants it (checked every 2 s), Screen Recording's
  once capture works (its grant applies only to a new process), a pen backend's once a sample gets
  through. The desktop window's status card and the tray tooltip show them; on macOS
  with "Open System Settings" (the pane of the permission) and, for Screen Recording, which needs a
  new process, "Restart Inkbridge". `inkbridge-host` prints each new one; its fixes name the
  terminal app, the app's name Inkbridge.
- **Cable diagnostics:** the host's TLS listener remembers for 30 s why a connection failed its
  handshake, so the iPad's `usbmuxd` relays can ask. An iPad that waits for another computer refuses
  this host's certificate (`access_denied`): the log says "The iPad <serial> on USB is waiting for
  another computer" once per episode (until the refusals stop for 30 s or a session runs). Other
  handshake failures on cable links (iPad relays, Android tethering) are logged at info with the
  reason, at most once a minute per device. Meanwhile the iPad is dialled at every look, and
  "connecting over the cable" goes to the debug log.
- **Cancel while connecting:** both apps name the computer they connect or reconnect to and have a
  Cancel button. The core's `Attempt` stops `Client::connect` and `Client::reconnect`
  (`Cancelled`) and `Client::better_session` at once, the handshake included; a session that started as the cancel
  came is closed. Cancel on the home screen leaves it ready; on the pad it goes back to the
  computers. Tested in the core with a computer that never answers; not yet on the devices.

- **Ports on macOS:** macOS can give a dual-stack UDP socket on port 0 a port that an IPv4 socket
  already holds, and lets one bind a port held on `0.0.0.0`. IPv4 datagrams to that port then reach
  the other socket: a QUIC handshake over it times out after 5 s (seen as loopback tests failing now
  and then). Dual-stack sockets now take their port over IPv4 first, where the kernel checks. A
  host that picks its own port (its preferred one taken) picks one whose TCP side is free too, so
  the TCP fallback always listens beside QUIC.

## One session when Wi-Fi and the cable both answer (2026-12-08)
Seen with an iPad on a cable whose Wi-Fi also reaches the computer: a tap started a session over
Wi-Fi (the host built an encoder for it), and about 1 s later the cable session replaced it ("the
tablet reconnected, ending its previous session"). With one tablet at a time, the Wi-Fi session
first took the computer over from the other tablet. The core raced Wi-Fi and the cable and took
whichever connected first, which is nearly always Wi-Fi, since the computer dials the cable only
at its next look. Now, when the cable is likely there, the core holds the network's connection
unused (no handshake, so no session on the host) for up to 2 s from the start and takes the
cable if the computer dials it by then (`prefer_cable` in `ib-ffi/src/client.rs`). Likely means
the computer reached this tablet over the cable last time (per computer, while the app runs), or,
never heard either way, an Android tethering interface is up. Without a cable link, and on an iPad
before the computer has dialled it on the cable, Wi-Fi is not held at all. A cable that stays
silent through the head start costs that wait once, then none until the computer dials it again.
Cancel works during the wait. Tested in the core with fake cables and a host on two links: cable
answering gives one session, over the cable; no cable means no wait; a silent cable means
2 s once. Not yet tried on the devices.
A host busy with another tablet dials a tablet on the cable at most every 3 s, so the head start
caught only about half of the take-overs. Now the host's cable links look at once, unpaced, when a
paired tablet connects over the network (`CableLink::hurry`), so the held Wi-Fi connection loses
to the cable also on a busy host (in the test, the cable is dialled within milliseconds:
`a_tablet_connecting_over_wifi_is_dialled_on_its_cable_at_once`). The head start is now 2 s, not
1.5 s: on Android, with the pad left, nothing listens on the tethering address, so the host's dial
there runs to its 1.5 s timeout before the next one, and the cable may answer up to about a second
after the tap. Not yet measured on the TB331FC (tap to cable with the cable paused). The Wi-Fi
connection the tablet held and closed is logged at debug level, not as a "connection not
admitted" warning.

## A tap after leaving the pad went over Wi-Fi (2026-12-09, TB331FC, Windows)
Moving a Wi-Fi session onto the cable worked, but leaving the pad and tapping the computer again
connected over Wi-Fi, and the computer's dials on the cable timed out for good. The tablet still had
a UDP socket on the cable's port: the pad's `PenInput` and `InkTrail` held the ended session until
Android's garbage collector freed them, and a quinn connection keeps its socket while any handle of
it lives. So the computer's dials reached a listener that accepted nothing, and the tap's own
listener couldn't bind and gave the race to Wi-Fi at once. Now the pad objects hold the session
weakly (both apps), a session drops its endpoint when its connection closes, and listening on the
tethering address retries while the port is being freed, as on `usbmux`. Tests:
`a_usb_listener_frees_its_port_with_its_last_connection` (ib-transport),
`the_pad_objects_do_not_keep_the_session` and `an_ended_session_lets_its_link_go_while_still_held`
(ib-ffi). Two timing-dependent core tests were made robust. Confirmed on the TB331FC: both taps, before and after leaving the pad, connect over USB at once.

## Encoder backends (ADR-0015 step 1, 2026-12-09)
`ib-encode` now has `EncoderBackend` (codecs, the frames it takes, its devices, `open`), one list per
OS (`backends()`: Media Foundation, VideoToolbox, VA-API, openh264) and the choice rule
(`candidates()`: the chosen device, then hardware, then software; a GPU frame only on its own
adapter), tested with fake backends. The host's `make_encoder` walks that list instead of a `cfg`
match, and the VA-API-only "given up for the process" state became the backend-neutral `GivenUp`
(test: `a_hardware_encoder_on_memory_frames_that_keeps_failing_gives_way`). Media Foundation's
devices are the DXGI hardware adapters by LUID. Checked on Windows with the TB331FC over Wi-Fi and
USB: the same encoder as before (NVIDIA H.264 Encoder MFT on the RTX 5060). Still to check: the Mac
(VideoToolbox) and a Linux desktop (VA-API, then openh264), whose code changed only in where it is
called from.

Step 2, the same day: `inkbridge-host --list-encoders` lists the GPUs and the CPU (here
`pci-10de-2d05` RTX 5060, `pci-8086-7d67` Intel Graphics, `cpu`), `--encoder ID|auto` chooses one,
and the desktop app has "Video encoder" in Advanced (kept in `settings.json`, the host restarts to
apply it). On Windows capture makes its D3D11 device on the chosen GPU (`on_adapter`, our own start
of the `windows-capture` thread). Checked with the TB331FC: `--encoder pci-8086-7d67` captured on the
Intel iGPU (no monitor on it; Windows copies the picture over) and encoded with Quick Sync. The
virtual display driver showed up as a second "RTX 5060" adapter in DXGI; it is now taken as the GPU
it renders on. Measured (`docs/latency.md`): screen 26 ms on the RTX 5060 versus 38–39 ms on the iGPU, encode
5 versus 11 ms. Still to see: the desktop app's new menu on screen.

## A starting host leaves another host's extra screen alone (Windows, 2026-12-08)
Seen twice: the tablet's picture froze or went black on the extra screen, with nothing in the log,
and choosing another display and the extra screen again brought it back. A host starting took
every Virtual Display Driver monitor its own process doesn't hold off the desktop (the clean-up after
a crash), so a second host process took the running host's extra screen away. The trigger was
`cargo test --workspace`: `the_service_starts_reports_and_stops` and
`a_restarted_host_gets_the_same_port` start a whole host. Now the clean-up runs only in the host
whose runner serves the control endpoint, which makes it the only host (ADR-0016). The command line
and the app pass `LeftoverScreens::serving(...)` (`ib-host/src/leftovers.rs`). Everything else,
including the tests and a host whose endpoint couldn't be served, leaves the displays alone.
Checked live before ADR-0016, on a combined build with the earlier design: the service test ran next
to the tray app streaming the extra screen, and the screen stayed. Not yet tried live on this design.
`--detach-virtual-display` still detaches without asking, as it is run by hand.
Follow-up: a running host doesn't notice when its extra screen is taken off the desktop by anything
else (the capture stops delivering frames without an error). It should recover the screen or tell
the tablet.

## One-finger touch when no pen is around (2026-12-07)
Decisions and their reasons: ADR-0018 (`docs/adr/0018-one-finger-touch.md`). Where the computer takes real
touch (`TouchGestures { native: true }`), a touch that starts while the pen is out of range, more than
1 s after its last event (hover, contact or leaving range), goes to it as on its own touchscreen. A
pen hovering or touching counts as around however long it rests still. Every finger is a contact at
once, a tap is a click, a drag scrolls or moves, a long press is whatever the OS does with touch. Up to
five fingers, each with a stable id while it is down. The kind of touch is chosen when its first
finger lands and kept until every finger is up; the pen coming near (even hovering), the OS
cancelling the fingers or the switch turning off cancel it without a click. While the pen is in
range, and sooner after it left, fingers keep the two-finger rules above (palm rejection while
writing).
- A "Touch" switch on the pad, next to Ink, turns it off; on by default, kept by the core's `Client`
  in `settings.json` (`finger_touch`).
- Both apps report every pen lift as hover and ask the core for "away" at once. A pen that hovers
  sends its hover within the 60 ms grace (`PEN_AWAY_MS`) and stays around. One that never hovers
  (iPads without Pencil hover, some Android pens) says nothing more, so it counts as out of range
  after the grace and fingers touch a second later. Not checked on devices yet: whether every
  hovering pen sends hover within 60 ms of its lift (one that doesn't shows out of range on the
  computer for a moment, and comes back with its next hover).
- A palm the OS rejects while other fingers stay (Android 13 and later flag it, iPadOS cancels its
  touch) is cancelled on its own: no click, and the other fingers go on.
- Windows marks as primary (the one apps take as the mouse) the contact that went down while no
  other was down, for its whole life; after it lifts, no contact is primary until every finger is
  up, as on a real touchscreen (`ib-inject/src/primary.rs`).
- **Limitation:** macOS, Linux without touch injection and pen-only sessions have no one-finger
  touch, and the switch is hidden there: the host can't inject real touch, or the tablet shows no
  picture to touch. Fingers keep scroll and pinch.
- **Limitation (Linux):** the uinput and portal touch backends lift a cancelled contact like an
  ended one, so a direct touch cancelled by the pen, a rejected palm or the switch may click there.
  uinput could mark the slot as a palm (`MT_TOOL_PALM`) first; the portal has no cancel. Not built
  or checked on Linux yet.
- With several tablets, the computer's pen on another tablet (`PenElsewhere`) counts as around:
  fingers here keep the two-finger rules, so a stray finger doesn't take the pen from a tablet where
  it hovers, and the pen moving there cancels a direct touch here. The host drops fingers while that
  tablet's stroke runs (ADR-0014).
- The host turning real touch off during a direct touch (it lost the picture) cancels the touch, so
  no move or lift without its `Down` reaches the pen cursor mapping.
Checked on 2026-12-08 with the Android app and the Windows host: a tap clicks and a drag scrolls with
the pen away, a finger within 1 s of the pen and beside a resting or hovering pen does nothing, the
switch off stops it, a palm while drawing makes no stray clicks. Still to check: the iPad app (needs
a build on the Mac), long press, five fingers, several tablets, Linux hosts.

## Capture after leaving the extra screen (Windows, 2026-12-08)
Seen twice in a live session: a tablet that left its extra screen for the main display kept the
extra screen's last frame, frozen, while the pen worked on the main display. The host log said
`video pipeline stopped: screen capture unavailable: ItemConvertFailed` about 0.7 s after the
switch. Leaving the extra screen takes the virtual monitor off the desktop, and Windows is still
reconfiguring when capture of the main display starts. The monitor is found (the capture backend
looks it up again at every start, so nothing stale is used), but Windows refuses to make a
capture item for it (`CreateForMonitor` in windows-capture). The video thread gave up on that first
error, and nothing restarted it: choosing the display again did nothing because both apps
never sent a choice of the display already shown. A new session worked.
- The video pipeline now tries to start capture 8 times, 250 ms apart (about 1.75 s), logging each
  failure, before it reports the screen-capture problem, and for at most 2 s when each try is slow.
  Only an unavailable screen is retried; a missing permission or another failure is not.
- A session whose pipeline stopped this way tries again when the displays change, as one without
  a picture did.
- Both apps send the choice of the display already shown too (the ink is cleared only for another
  display). Without a picture the host restarts capture for it, so choosing the display again
  retries. With a picture running it only sends the menu and a keyframe, so a mis-tap doesn't
  freeze the picture.
- Tried live 2026-12-09 (HP OMEN Slim 16, Samsung SM-X610): six display switches, the picture back
  each time in 0.5-0.7 s.

## The iPad on USB after a dropped session (Mac, 2026-12-10)
Seen with the iPad and the TB331FC on one Mac host: after the iPad's session dropped, the iPad
showed a black pad for 10 minutes before the host dialled it again, and later it didn't connect at
all while the host held three relays to it with no session. The host dials an iPad only once the
relays of its last dial have closed, and two things kept them open:
- A relay waited for both sides to close. A suspended iPad keeps its side open, so the relay
  outlived the host's side. Now the host's side ends it (`usbmux::Stream::relay`, over owned halves of
  each socket, without a lock); the host always closes in the end, also after the iPad has.
- The host's TCP listener kept the connections of a session that arrived only in part until another
  connection came in. Now the first one lets them go after the handshake time (5 s) and records "the
  tablet opened only part of a session" for the relay (`tcp::accept_loop`).

Also, the reason for a failed handshake was never found on macOS and Linux: the listener on `[::]`
recorded it under the relay's IPv4-mapped address, and the relay asked with plain IPv4, so "The
iPad … on USB is waiting for another computer" never appeared. One key now (`Failures::key`).
Tests: `a_relay_ends_when_the_host_closes_its_side`, `the_host_lets_go_of_part_of_a_session`,
`the_host_says_why_on_a_dual_stack_listener_too`; each failed before its fix.

With the host fixed it dialled again every 5 s, and the iPad, in front and unlocked, still didn't
answer for 90 s. The client core's log on the iPad (ADR-0019, new) showed why, in a reproduction
(the host restarted while the iPad was in session):
- Each reconnect first dialled `127.0.0.1` at the computer's port, meant for `adb reverse` on
  Android. On an iPad that is its own cable listener: two TLS clients met ("got ClientHello when
  expecting ServerHello") and the cable's wait ended at once, so the iPad came back only if the
  network reached the computer. Now only Android and desktop builds try loopback
  (`UsbLink::adb_reverse`).
- A dropped session's reconnect listened on the cable only for the pad's loop interval (1.5 s),
  while its network dials took about 6 s, so the cable refused the computer most of the time. It
  now listens for the whole attempt, as long as a tap's (`CONNECT_WAIT`, 8 s).

Checked live on 2026-12-10 (Mac host, iPad on `usbmuxd`, TB331FC on adb): with the host restarted
while the iPad was in session, the iPad was back on the cable 1 s after the host started, on its
first dial. Tests: `an_ipad_never_dials_its_own_cable_port`,
`a_dropped_session_comes_back_over_the_cable_while_the_network_is_silent`.

The home screen's cable wait (`Client::wait_usb`) listened for one paired computer at a time,
taking turns every 2 s: with two computers paired, every other turn refused the one on the cable
("The iPad … is waiting for another computer"), up to 2 s later per other computer. It now listens
for every paired computer at once (`UsbmuxListener` and `TabletListener` take a list, and the
connection says which computer dialled; over TCP all three channels must come from it). Test:
`the_cable_waits_for_every_paired_computer_at_once`. Checked on the iPad the same day: from the
home screen it connected over the cable 1 s after the host started, on the first dial, without a
refusal.

## The screen chosen in macOS's picker (ADR-0020, 2026-12-10)
The desktop app on macOS 15.2+ captures only displays chosen in the system screen-sharing picker
(`SCContentSharingPicker`), so it needs no Screen Recording permission and macOS shows no warning
about bypassing the picker. When a tablet needs a display not chosen yet, the host shows the picker
and the tablet waits, as long as it takes, with a problem in the window naming the display to
choose (`CaptureError::NotChosen`, `ProblemKind::ChooseScreen`). Each choice is kept by display
until the host stops. Cancelling the picker or stopping the sharing in the menu bar leaves the
tablet without a picture until it asks anew (chooses a display, connects again). **Advanced →
Capture the screen without asking** (`direct_capture`) brings back direct capture with the Screen
Recording permission. The terminal and background host, and macOS before 15.2, always capture
directly.

A test app on macOS 27.2 without the permission (2026-12-10): a display chosen in the picker was
captured (21 frames, none black), and the same choice started two later captures, also with the
picker made inactive. The permission stayed off, and no prompt came.

Checked live in the app with the TB331FC on adb (2026-12-10): the host waited for "Built-in
display", the picture started within a second of the choice, and the tablet's reconnect reused the
choice with no picker. Not checked yet: whether the picker offers the extra screen, and the iPad.
The app now opens its window when opened by hand. Only the login item (`--at-login`) keeps it in
the menu bar.

## Open issues
- Windows: a VPN adapter is put last in the pairing code only when its name says so ("OpenVPN
  Wintun", "PANGP Virtual Ethernet Adapter", "... AnyConnect ..."). One renamed to a generic name
  ("Ethernet 3") is taken for the local network.
- Windows: root cause of occasional rejected pen events (a resync workaround exists, commit 715fd92).
  Not reproduced on 2026-12-09: none in 25,232 traced pen samples (about 150 strokes, three hours,
  `RUST_LOG=ib_host::pen_samples=trace`). Trace again when they come back.
- Possible brief flicker on the tablet after a View (zoom) gesture. Likely cause (from the code,
  not yet seen on the tablet): the host sends `SetRegion` at once, while frames of the old region
  are still in the pipeline; the tablet drops its preview stretch on `SetRegion`, so those frames
  show at the new scale for a moment. Fix when confirmed: each `VideoChunk` names the region it
  shows (a protocol minor version), and the tablet switches the layout with the first such frame.
- Windows, Media Foundation, under GPU load from another process: the encoder slows to 50-90 ms a
  frame (median 65 ms with a WebGL page holding the RTX 5060 at 100%), about 15 fps with that much
  more delay. Until 2026-12-09 the host took any frame over 50 ms for a stuck encoder and reopened
  it (8 times in 7 s under that load, about 100 ms without a picture plus a keyframe each time; the
  rare "no output in time" seen before was most likely this). Now it waits up to 500 ms: 0 reopens
  in 60 s under the same load. A frame past that is a stall (`EncodeError::Late`): skipped, with a
  keyframe after it; 3 stalls in a row rebuild the encoder like a failure. A higher GPU priority
  doesn't help (tried 2026-12-09): Windows grants `IDXGIDevice::SetGPUThreadPriority(7)` and the "high" process class
  (`D3DKMTSetProcessSchedulingPriorityClass`) without admin rights, but under the same 100% load the
  fake tablet got the same picture with and without them (26 fps, frames 43 ms apart at the median,
  65 ms at p99, 60 s each), so the limit is not the encoder's turn on the GPU. Not merged.
- Wi-Fi stalls: on the campus network the link pauses for 100-230 ms every 5-10 s and loses 14-40
  packets in a burst (host log, `RUST_LOG=info,ib_host::server=debug`, "video link" lines). The
  picture freezes for that long. QUIC used to buffer up to 10 MB of video unseen during a pause and
  deliver it late (p95 up to 720 ms); its send window is now 128 KB, so the writer blocks, the
  pipeline skips frames, and the worst p95 in a 60 s test was 227 ms. Not tried: turning AirDrop and
  Handoff off on the Mac (they make the Wi-Fi radio leave the channel), and a quiet network.
- Reconnecting: the pad reconnects by itself when the connection drops (host restarted, Wi-Fi
  blinked), and the host lets a reconnecting tablet replace its dead session at once. With the cable
  likely there, Wi-Fi waits up to 2 s for the computer to dial the cable (see "One session when
  Wi-Fi and the cable both answer"). A stroke in progress ends at the drop; the next stroke works
  (checked by restarting the host during a 9 s stylus stroke).
- macOS: a monitor plugged in while the host runs is not offered until the host restarts (Core
  Graphics reads display modes once per process, ADR-0008).
- `docs/latency.md`: still to measure Windows over Wi-Fi, the Intel iGPU and a Linux host.
- Linux NVIDIA: VA-API can't use NVENC; NVIDIA GPUs fall back to openh264. A direct NVENC backend is a
  follow-up (load `libnvidia-encode.so` at runtime; MIT-licensed headers).

# ADR-0014: Several tablets on one host

- Status: Accepted (option B, built in steps; steps 1–4, 6 and 8, decision 8, and step 7 on macOS and Windows done, step 7 on Linux built but not yet compiled or tried on GNOME, see `docs/status.md`)
- Date: 2026-12-08

## Context
The host serves one tablet at a time. `Host` holds one `session: Mutex<()>` ("One tablet at a time
(there is one pen)", `crates/ib-host/src/server.rs:167`), and a second tablet waits or is refused as
`Busy`. Protocol 0.6 ([ADR-0013](0013-one-tablet-takes-over.md)) adds `InUse`, `TakeOver` and `TakenOver`, so a tablet
the user picks up can take the computer over from the other one. The user wants more than that: if
two tablets are connected, both should work.

Three things stand in the way. Only the first comes from the OS.
- **The pen.** Each OS has one system cursor. On macOS a tablet event is a mouse event with a
  tablet subtype, posted into the one HID event stream (`ib-inject/src/macos.rs`, constant
  `DEVICE_ID = 1`). On Windows a synthetic pen device has exactly one contact ("For PT_PEN this value
  must be 1", [CreateSyntheticPointerDevice](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-createsyntheticpointerdevice)),
  and only the primary pointer is promoted to mouse input
  ([Pointer flags](https://learn.microsoft.com/en-us/windows/win32/inputmsg/pointer-flags-contants)).
  The Linux portal path is one mouse-like pointer.
- **Host state.** The session lock, `link`, the shown `display`, `HostStatus.tablet` and the display
  model (`displays.rs` `GLOBAL`: one `chosen`, one `extra`, one grace counter) are process-wide.
  Capture reads the global choice (`platform::mac_source` / `windows_source`). The one pen thread
  (spawned once, `service.rs:122`) gets untagged `PenInput`s. `HostStatus.problems` is host-wide
  too: a session's end clears every session problem (`ScreenCapture`, `SoftwareEncoder`), so with
  several tablets they need to be keyed by session (done in step 4: `Problems::for_session`).
- **The pen stream.** `PenStream` drops any sample with `t_us` at or below the last one and any
  batch with an older `seq` (`ib-session/src/pen_stream.rs`). Each tablet has its own clock and
  sequence, so feeding two tablets into one `PenStream` would silently drop most of one tablet's pen.

Video is not the limit. Capture, encode and the virtual-display APIs all allow more than one
instance. `VideoPipeline` already owns its capture, encoder and thread, and `SessionState` is already
per session. The exceptions are the Linux portal stream (one `PipeWireScreenSource` slot shared by
clones, "Only one clone should capture at a time", `ib-capture/src/pipewire.rs:69`) and the extra
screens (one VDD monitor on Windows, one fixed serial on macOS).

## Options

### A. One tablet at a time, the newer one takes over (ADR-0013, done)
The host keeps one session. A tablet the user opens while another is in session gets `InUse` and
answers `TakeOver`. The old one gets `TakenOver { by }` and closes. A tablet that connected on its own
(cable loop, reconnect) answers `Goodbye`, so two tablets don't push each other out in a loop.
- **Per OS:** the same on macOS, Windows and Linux. No OS limit applies.
- **User-visible:** one tablet works. The other shows who took over and stays idle until the user
  opens it again.
- **Latency/CPU:** unchanged.
- **Effort:** done.
- **Risks:** low. Clients before 0.6 get `Busy` as today.

### B. Several tablets, each with its own picture, one pen active at a time
Each tablet has its own session: its own connection, display choice, capture, encoder and status
entry. A pen arbiter in the pen thread decides which tablet owns the OS pen. The owner keeps the
pen while it is in contact. Another tablet's contact takes over from an owner that is only hovering
or out of range. A hover takes only a free pen. Hand-over is `release()` (proximity out), then
`set_display` if the display differs, then the new sample.
- **macOS:**
  - Real displays: yes. ScreenCaptureKit allows several streams and VideoToolbox several sessions
    on the shared media engine ([Apple forum](https://developer.apple.com/forums/thread/831532)).
  - Pen: one at a time. A switch is one proximity event and a new display origin, well under 1 ms.
  - Two extra screens: yes, once the `CGVirtualDisplay` serial includes the tablet. Today every
    display uses vendor 0x1b1b, product 0x1b01 and serial `1 + sharp` (`macos_virtual.rs:161`), so
    macOS would mix up the two arrangements. A reported ScreenCaptureKit bug
    ([FB17797423](https://developer.apple.com/forums/thread/786829)) can show the wrong virtual
    display after another one is added or removed. That is exactly one tablet leaving while the
    other's extra screen stays.
- **Windows:**
  - Real displays: yes. One Windows Graphics Capture session and one Media Foundation encoder per
    tablet. GeForce cards cap concurrent NVENC sessions, but every figure since 2020 is at least 2
    ([NVENC note](https://docs.nvidia.com/video-technologies/video-codec-sdk/13.1/nvenc-application-note/index.html)).
  - Pen: one at a time, with today's one synthetic pen device. `set_display` enumerates monitors
    (`ib-inject/src/windows.rs:284`), so cache the origin per display.
  - Two extra screens: the driver is installed with one monitor (`vdd_setup.rs:191`), and
    `ensure_mode` rewrites the settings with count 1 (`windows_virtual.rs:218`). Two screens need
    count 2 at install, a free monitor per tablet, side-by-side placement and a detach of only the
    tablet's own monitor. Existing installs need one `RELOAD_DRIVER`, which Windows logs as a
    user-mode driver crash. Until then the second tablet shows a real display.
- **Linux (Wayland):**
  - Main display: one portal stream per process. Two tablets need a fan-out of the latest frame,
    each with its own crop. A first version can let only one tablet use the main stream.
  - Pen with uinput: one device maps to one monitor through GNOME's per-VID:PID setting
    (`docs/linux.md`, `…/tablets/494b:0001/`). Both tablets on the main display need no remapping.
    A tablet on its own extra screen needs its own pen and touch devices with distinct product ids.
  - Pen without uinput: one pointer. On virtual streams xdg-desktop-portal refuses absolute
    positions today ([#2077](https://github.com/flatpak/xdg-desktop-portal/issues/2077)), with or
    without this change.
  - Two extra screens: two RemoteDesktop sessions, one consent dialog per tablet. Restore tokens are
    single-use ([portal docs](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.ScreenCast.html)),
    so each tablet needs its own token file instead of the one `wayland-extra-screen-token`.
- **User-visible:** both tablets show their picture. Whichever pen touches its screen draws. A pen
  hovering over the idle tablet does not steal the cursor. Touch and scroll from the other tablet are
  dropped while a stroke runs. Keys from both go to the focused window. The tablet without the pen
  still draws its grey local ink trail, which never lands, unless a later protocol minor tells it
  "the pen is on the other tablet".
- **Latency/CPU:** the pen path adds one lookup per input, so pen latency stays the same. Video
  doubles:
  - macOS: two encodes share the media engine. Frames collide rarely because ScreenCaptureKit sends
    a frame only on change. Expect the same median and a slightly worse p95.
  - Windows: NVENC encode is 4 ms (`docs/latency.md`), so a second session is cheap.
  - Linux: the heaviest. Capture is a shared-memory read-back, and the main-display path also
    downscales on the CPU. Both double when both tablets mirror the main display.
  - Software encoder (openh264): one 1080p stream already takes 55 ms per frame on the Mac. A
    second session without a hardware encoder should be refused or limited.
  - Wi-Fi: two streams of up to 25 Mbit/s share airtime. The adaptive rate is per session. Over USB
    each tablet has its own link.
- **Effort:** roughly 1.5–3 weeks in total. Most of it is the server (session map, per-session
  display, cable loop, status and tray). The arbiter is 2–4 days with tests. Extra screens per OS
  come on top.
- **Risks:**
  - Video latency with two pipelines on one GPU or media engine, and on campus Wi-Fi.
  - The arbiter rules may feel wrong (a cursor stuck on the idle tablet, or flicker) until tuned on
    real devices.
  - Single-session assumptions are spread widely: `end_session`, the cable loop, the 15 s
    extra-screen grace, extra-screen naming, the tray and the logs. Several server tests use
    `host.session.try_lock()` and must be rewritten.
  - `SelectDisplay { index }` can race with the other tablet changing the display list. Resolve it
    against the list last sent to that session.
  - Display conflicts must move a session (for example to the main display), never close it.
    Otherwise `Client::better_session` (`ib-ffi/src/client.rs:280`) reconnects and pushes back.

### C. Several tablets, pens drawing at the same moment
As B, but the arbiter is bypassed for the pen. Each tablet gets its own pen device.
- **macOS:** not possible. Two pens' events become one cursor jumping between two places and one
  long drag. The `systemTabletID` / `deviceID` fields
  ([NSEvent](https://developer.apple.com/documentation/appkit/nsevent/systemtabletid)) let apps
  tell tablets apart, not draw with two at once.
- **Windows:** unknown. Two `PT_PEN` devices in one process can be created (Sunshine does it per
  client). Whether Windows accepts two pens in contact at once is not documented. Only the primary
  pointer reaches mouse-only apps and activates windows. Many apps keep one pen: SDL maps every
  Windows pen to one id ([SDL](https://discourse.libsdl.org/t/sdl-pen-only-allow-one-pen-on-windows/64879)),
  and web apps often handle only `isPrimary` ([Pointer Events](https://www.w3.org/TR/pointerevents3/)).
- **Linux with uinput:** possible with limits. On Wayland each tool has its own cursor and focus
  ([tablet-v2](https://wayland.app/protocols/tablet-v2), by design in mutter:
  [Hutterer](https://bugzilla.redhat.com/show_bug.cgi?id=1683844)). Keyboard focus is still one per
  seat, so two pens on two windows swap focus. X11 and XWayland apps (Krita 5) share one core pointer
  that jumps between the pens.
- **Linux portal:** not possible. There is one pointer and no tablet device type.
- **User-visible:** two people can draw at once in a few native apps on Windows or Wayland. In most
  apps the cursor jumps or one pen is ignored.
- **Latency/CPU:** as B.
- **Effort:** 2–3 days on top of B, plus an app compatibility matrix per OS.
- **Risks:** it works in few apps, never on macOS, and the behaviour depends on undocumented
  Windows rules. That conflicts with designing for most pens and setups.

## Recommendation
Finish A. Then build B in steps that each stand on their own, with "Several tablets at once" as a
setting. It stays off until two-tablet latency is measured on each OS. With it off, A's take-over
applies. Leave C out unless two people drawing at once becomes a goal.

On macOS and Windows keep one shared pen sink and switch its display at hand-over. That path is
proven today. Per-tablet pen devices are needed only on Linux with uinput, where a device maps to one
monitor. They are also the first step towards C if C is ever wanted.

Steps, each one approvable on its own:
1. **Take-over as `admit()`.** Build A's admission as one function (`Start`, `Replace(old)`,
   `Refuse`) with `max_sessions = 1`. N sessions later reuse it with a higher limit.
2. **Pen arbiter, still one session.** `PenInput` carries a session id. The pen thread keeps one
   source per session (`PenStream`, region, touch mapper, scroll and fling state), and it injects
   only for the focus holder. `Disconnected(id)` releases the sink only if that source held the
   pen. Tests in `simulate()`: two sources with clocks hours apart all inject, contact preempts
   hover, a stroke is never preempted, disconnecting B leaves A's stroke. No visible change yet.
3. **Per-tablet display state.** `Displays` keeps the shown display, extra-screen preferences and
   grace per tablet fingerprint. `VideoPipeline::start` and the capture sources take the display id
   instead of reading the global choice. Tests on the `Fake` backend with two owners.
4. **Several sessions, behind the setting.** A session map keyed by fingerprint, `max_sessions = 2`,
   a command channel per session (`DisplaysChanged`, `Stop`), `cable_want` asking for paired tablets
   not in session, `HostStatus.tablets` as a list, and the tray listing both. At most one extra
   screen: a newer request takes it, and the older tablet's session restarts its capture on the
   main display and tells the tablet (also when making the newer one fails after the old one was
   removed). The OS makes the screen without the display model's lock, so a consent dialog holds
   up no other session. Of two requests at once the newer one wins. On Linux keep one session on the main portal stream until
   step 6.
5. **Measure.** p50/p95 per tablet, alone and together, on macOS, Windows (NVENC) and Linux (VA-API),
   over Wi-Fi and USB. Decide the setting's default from the numbers.
6. **Linux main-display fan-out.** One portal stream, the latest frame shared by `Arc`, a crop per
   consumer. Done: `ib_capture::SharedSource`, see `docs/status.md`.
7. **Two extra screens.** Shared part done: the display model keeps an extra screen per tablet, up
   to `DisplayBackend::max_screens` and the session limit, and makes each for a `Slot` (place and
   tablet). A place has one screen at a time: a new one there waits until the last one is gone from
   the OS. Which screen a tablet takes when every one is in use follows decision 10. Windows done:
   two VDD monitors, one per tablet, placed right and left of the computer's monitors, held by the
   host's extra screens rather than judged by being on the desktop, and an older install moved over
   by one reload (not yet checked on the PC). macOS done: a serial per tablet (from the
   fingerprint, one per tablet and kind). There is no guard against FB17797423 (decision 10). The
   forum thread says the bug hits a stream started after the change, so restarting the other
   capture may cause it, and the frame keeps the size the stream was set to, so the size can't
   show it. An ignored hardware test checks for it. Linux built, not yet compiled or tried on GNOME
   (CI and a GNOME run confirm it): a token file per tablet, a portal session per extra screen, and
   a uinput pen and touchscreen per extra screen with product ids per place (`494b:0005`/`0006`,
   then `0007`/`0008`, …), freed at the next display change after the screen goes and on exit, each
   mapped to its own monitor once when a tablet shows it, on a thread of its own. Hand-over only
   switches pairs. Remapping one pair at each hand-over would start `gdbus` and `gsettings` on the
   pen thread and, since GNOME applies the setting later, put the start of a stroke on the other
   display.
8. **Optional, later minor:** tell the tablet without the pen that the pen is on the other tablet,
   so it hides its local ink and shows a hint. Only to clients that speak that minor. Done:
   protocol 0.7 `PenElsewhere`, sent at hand-over (`docs/protocol.md`).

Docs with step 4: `docs/protocol.md` (lines 23–24 say the host serves one tablet at a time),
`docs/architecture.md` and `docs/status.md`.

Consequences if accepted:
- + Both tablets work on every host, with one pen drawing at a time.
- + No protocol change is needed for the basic case. The display menu is already per session.
- − More host state per session, and more paths to test.
- − Two video pipelines cost GPU, media-engine and Wi-Fi time. The setting and measurement step
  guard latency.

## Decisions (maintainer, 2026-12-08)
1. **Use:** one person moving between tablets. Option B, one pen draws at a time. C is out.
2. **How many:** up to N, a setting (default 2). One more tablet takes over the session whose pen
   was used longest ago.
3. **What a tablet shows:** the display it used last time. If that is taken or gone, it mirrors the
   main display.
4. **Hover:** a hovering pen takes only a free pen. Touching the screen takes the pen from a tablet
   that is only hovering, never in the middle of a stroke.
5. **Other input:** touch and scroll from a tablet without the pen are dropped while another
   tablet's stroke runs. Keys always go to the focused window.
6. **Software encoder only:** a second tablet gets a lower size and frame rate, not a refusal.
7. **The "Several tablets at once" setting:** its default follows the measurements in step 5. It
   stays off until a clean A/B (one tablet, then two) is measured on macOS and on Windows (NVENC).
8. **An idle tablet:** a tablet whose pen hasn't touched or hovered for a few seconds streams at a
   lower frame rate while another tablet's pen is in use, and goes back to full rate at its first
   touch or hover. The tablet being drawn on keeps the encoder nearly to itself. Built
   (`ib-host/src/idle.rs`): idle after 3 s, then 30 fps, full rate again from the next frame. A
   hover counts as use also when that tablet doesn't get the pen. Finger gestures don't count.
9. **Linux main display (step 6):** built. One portal stream, shared by every tablet that mirrors
   the main display, each with its own crop.
10. **An extra screen per tablet (step 7):** built on macOS, Windows and Linux (Linux not yet
    compiled or tried on GNOME, see step 7). When every extra screen is in use, a tablet that asks
    takes that of a tablet not in session first, else that of the tablet whose pen was used
    longest ago, in the order of decision 2. macOS: two screens with no guard against FB17797423.
    Windows: the virtual display driver is installed with two monitors, and an existing install is
    moved over with one driver reload, which Windows logs once as a user-mode driver crash. The
    first extra screen goes right of the computer's monitors, the second left of them. Linux: one
    consent dialog per tablet the first time, each tablet with its own restore token. An older
    host's shared token goes to the first tablet that asks. Up to 8 extra screens. A gone screen's
    uinput pen and touchscreen are freed at the next display change. Two virtual monitors on GNOME
    50 are checked after merging, while the setting stays off by default (decision 7).
11. **The tablet without the pen (step 8):** told, in a later protocol minor, that the pen is on the
    other tablet, so it hides its local ink. "Elsewhere" means that another tablet holds the pen,
    also after its pen lifted, not only while its stroke runs.

## Claims to verify before building

Claims in the three studies to verify before building, weakest first:
- **Pen thread per session (input study): wrong.** There is one pen thread per host
  (`service.rs:122`), as the other two studies say. The arbiter therefore lives in that one thread.
  The design does not change.
- **Per-tablet pen devices on macOS and Windows (input study).** That apps tell pens apart by macOS
  device or tablet id is the study's own inference. On Windows, alternating injection between two
  `PT_PEN` devices (primary pointer hand-over, `CANCELED` flags, Windows Ink) is untested. Sunshine
  shows that two devices can be created, not that they behave. Hence the recommendation keeps one
  shared sink there.
- **FB17797423.** It comes from one forum thread. Whether it hits virtual displays our own process
  creates with our ScreenCaptureKit setup on macOS 27 is unknown. Needs an ignored hardware test with
  two `CGVirtualDisplay`s, one removed while the other is captured. The thread says: with two or
  more virtual displays, after one is removed and added again, a *new* `SCStream` may show another
  virtual display, although its filter names the right one, and the picture is clipped to the
  filter's size. Only removing every virtual display and adding them again cleared it.
  Nothing there says whether a stream that keeps running is hit. The ignored test
  `each_of_two_virtual_displays_shows_its_own_after_one_comes_back` (`ib-capture`) checks it: two
  displays, one removed and added again, then a new capture of each. Not run yet.
- **NVENC session cap.** The studies give "well above 2", "8, I believe" and "12 (SDK 13.1)". All
  exceed 2, but check two concurrent sessions on the RTX 5060 with the installed driver.
- **Mirroring the same display twice.** Two ScreenCaptureKit streams were confirmed for *different*
  displays and two Windows Graphics Capture sessions for different monitors. Two sessions on the
  *same* display or monitor is the mirror case and is not confirmed.
- **Two-stream latency.** "Same median, slightly worse p95" on macOS and "negligible" on Windows
  are estimates. Nothing was measured, the MacBook's encode-engine count is unknown, and the effect
  on the already stalling campus Wi-Fi is open.
- **Linux `gsettings` remapping "tens of ms".** This is an estimate. It no longer decides anything:
  each display has its own uinput pair (step 7), so hand-over remaps nothing.
- **Portal path "the arbiter switches the target stream" (input study).** On virtual streams the
  portal refuses every absolute position today (#2077, `docs/linux.md`). This only works for real
  monitors.
- **GNOME with two virtual-monitor sessions.** Unverified on GNOME 50. Step 7 on Linux was built
  before this check. It is checked after merging (decision 10), and step 7 on Linux counts as done
  only then.
- **VDD monitor count.** "No hard cap" rests on reading `Driver.cpp` at 25.7.23 and a third-party
  "1–5". Also unchecked: whether two monitors with one shared EDID and mode list keep both tablets'
  shapes, and how the reload affects an existing arrangement.
- **Arbiter timings.** The 150–300 ms hover window and "contact preempts hover" are guesses. Also
  open: whether an Android or Apple pen lying near the idle tablet keeps sending hover. Tune on the
  TB331FC and the iPad.
- **Effort.** Estimates range from 1.5 to 3 weeks, and the line counts are guesses. Treat them as
  order of magnitude.

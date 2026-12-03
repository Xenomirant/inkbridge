# ADR-0011: Host backends by capability: input, displays and cable links

- Status: Accepted
- Date: 2026-12-04

## Context
After macOS, Windows and Linux hosts, three host-side seams had grown by accretion:
- `PenSink` had twelve methods (pen, touch, scroll, pointer, keyboard, display choice), most of
  them "unsupported" by default, with a separate `keyboard()` flag.
- Display choice and the extra screen were ~480 lines of `platform.rs` on eight process-wide
  statics, each function branching per OS, and untestable without real displays.
- USB links were three mechanisms with different lifecycles: tethering inside the server loop,
  `adb reverse` on its own thread, `usbmuxd` as a free-running task.

## Decision
- **Input:** `PenSink` keeps the pen (`emit`, `release`, `set_display`) and reports what else the
  backend has: `pointer()` → `PointerSink` (touch, scroll, pointer moves), `keys()` → `KeySink`
  (text, keys), `None` where it can't. The advertised keyboard follows `keys()`.
- **Displays:** `crate::displays::Displays` holds the logic once (choosing, the two kinds of extra
  screen and their size steps, the grace after a session, falling back when the shown display is
  gone) over a `DisplayBackend` trait (list, can choose, create a `VirtualScreen`, size steps);
  macOS, Windows and Linux are small backends; tests use a fake. `platform.rs` keeps entry points.
- **Cable links:** `crate::links::CableLink::reach(want, host)`. The server decides whom to reach
  (`Want::Any` paired tablets while idle, `Want::Upgrade` the current tablet on Wi-Fi, `Nothing` on
  a cable) once a second; tethering, `usbmuxd` (defaults) and adb (Advanced) are links the service
  adds.

## Consequences
- + A new OS or device class implements a narrow trait; the logic around it is shared and tested.
- + Display and link policy are unit-tested with fakes.
- − One more indirection (trait objects) on paths that are not hot (the pen path is unchanged).

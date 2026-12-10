# ADR-0018: One finger touches the computer when no pen is around

- Status: Accepted. Amended 2026-12-08: a pen in range counts as around however long it rests
  (decision 1), and every pen lift asks whether the pen left (decision 7). Decisions 8 and 9 added
  the same day.
- Date: 2026-12-07

## Context
Fingers on the tablet reached the computer only as two-finger gestures. Once two fingers had moved
4 mm they became a scroll or a pinch, or real touch where the host injects it (`TouchGestures
{ native: true }`, protocol 0.5). One finger did nothing. That kept the palm resting while writing
from clicking, but tapping a button or dragging a window needed the pen. The user wants the tablet
to work as the computer's touchscreen while the pen is put aside.

Most of it is there already:
- The host injects real touch on Windows and on Linux with touch injection, and says so in
  `TouchGestures`, only when the tablet shows a picture (host `set_up_touch`).
- `Touch` frames carry up to five contacts (`TouchContact::MAX`) with `Down`, `Move`, `Up` and
  `Cancel`, and the host maps any number of them (`ib-host/src/touch.rs`).
- The finger rules live in the shared core (`crates/ib-ffi/src/pen.rs`,
  [ADR-0010](0010-client-logic-in-the-core.md)), which also sees every pen event with the tablet's
  own timestamps.

macOS has no touch injection, and a session without a picture has nothing to touch.

## Options

### A. Fingers as a touchpad (relative pointer, tap to click)
Works on every host, macOS too. But the picture is under the finger: a hand on a screen expects to
touch what it sees, not to push a pointer from elsewhere. The computer's own touch handling
(scrolling with inertia, long press, the on-screen keyboard) is lost where it exists.

### B. Fingers as the computer's touchscreen, where it takes real touch (chosen)
Each finger is a contact at once, as on the computer's own screen. Hosts without real touch keep
today's two-finger rules.

### C. Touch after a delay or a slop, as the two-finger rules do
Keeps a resting palm out without any rule about the pen. But a tap is no longer a tap, and every
drag starts late. Rejected: latency comes first.

### D. Each app decides
Rejected by ADR-0010: the rules would exist twice and drift.

## Decision
1. **When:** one finger touches the computer where it takes real touch, the user's switch is on, and
   no pen is around: the pen is out of range (its last state is neither hover nor contact, however
   long ago) and sent no event (hover, contact or leaving range) in the last **1 s**, and the
   computer's pen is not on another tablet (`PenElsewhere`). Otherwise fingers keep the two-finger
   rules.
   - The pen on another tablet counts as around (added in review): one stray finger on an idle
     tablet would otherwise take the pen from a tablet where it hovers.
   - A pen in range counts as around however long it rests still. Until 2026-12-08 the 1 s window
     alone decided, so a hand beside a pen held still above the screen touched the computer
     (amended with the user).
   - 1 s is the user's choice, not a measurement: long enough that a hand landing as the pen leaves
     between words is still taken as resting, short enough that putting the pen down and touching
     works almost at once. It is not a setting.
2. **Once per touch:** the kind of touch is chosen when its first finger lands and kept until every
   finger is up. A hand that lands near the pen never turns into touch halfway, and a touch never
   turns into a gesture.
3. **Every finger at once:** `Down` when it lands, `Move` as it moves, `Up` when it lifts, with no
   slop. Up to five fingers; a sixth is ignored until it lifts. Each finger keeps one protocol id
   (0–4) while it is down; a lifted finger's id is free again from the next frame.
4. **Cancel, not lift:** when the pen comes near (any pen event, hover included), the computer's pen
   moves to another tablet, the OS cancels the fingers, the switch is turned off, or the computer
   stops taking real touch (it lost the picture and maps fingers at the pen cursor), every contact
   ends with `Cancel`. A lift would click under
   the hand; a cancel tells the computer to drop the touch. The pen wins, as it already did over
   two-finger gestures.
5. **A switch, on by default:** "Touch", next to "Ink", kept by the core's `Client` in
   `settings.json` (`finger_touch`; a missing key reads as on). On because the 1 s rule already
   keeps the writing hand out; off returns to the two-finger rules. It is shown only where the
   computer takes real touch.
6. **No protocol change:** `Touch` frames already carry all of it. A frame still lists every finger
   down, and the host's keep-alive still repeats resting fingers.
7. **A lift asks whether the pen left:** the apps report a lift as hover, and only a hover exit as
   leaving range. A pen that never hovers (iPads without Pencil hover, some Android pens) sends
   nothing after a lift, so by decision 1 it would stay around for good. Both apps therefore ask the
   core for "away" at every lift; a pen that hovers sends its hover within the 60 ms grace
   (`PEN_AWAY_MS`) and stays around.
8. **One finger cancelled alone:** a palm the OS rejects while other fingers stay (Android 13 and
   later flag its pointer going up with `FLAG_CANCELED`, iPadOS cancels its `UITouch`) ends with
   `Cancel` on its own; the other contacts go on. A two-finger gesture it is part of is cancelled.
9. **One primary contact on Windows:** Windows takes the primary contact as the mouse. It is the
   contact that went down while no other was down, for its whole life; after it lifts no contact is
   primary until every finger is up, as on a real touchscreen (`ib-inject/src/primary.rs`). Marking
   the frame's first contact instead moved the mouse between fingers.

Not done: a finger as a mouse on hosts without real touch, a configurable delay, the app's own
long-press or right-click (the computer's touch handling does that).

## Consequences
- + Tap, drag, long press and up to five fingers work as on the computer's own touchscreen. The
  first frame goes out with the finger's first event: no added latency.
- + Near the pen nothing changes, so a palm resting while writing stays out.
- − macOS hosts, Linux hosts without touch injection and sessions without a picture have no
  one-finger touch. The switch is hidden there and fingers keep scroll and pinch.
- − A hand that lands more than 1 s after the pen left range touches the computer. The switch
  turns that off.
- − A pen that never hovers leaves range on the computer 60 ms after each stroke. A hovering pen
  whose hover comes later than that does too, for a moment, until its next hover.
- Fingers now come and go within one touch, which two-finger gestures never did, so the touch
  injection on the host sees contacts start and end at any time (decision 9).
- − On Linux the uinput and portal backends lift a cancelled contact like an ended one, so a
  cancelled touch may click there. uinput could mark the slot as a palm (`MT_TOOL_PALM`) first; the
  portal has no cancel. Not built or checked on Linux yet.
- With several tablets ([ADR-0014](0014-several-tablets.md)) the pen on another tablet counts as
  around: while the computer's pen is there (`PenElsewhere`), fingers here keep the two-finger
  rules, and the host drops them while that tablet's stroke runs.

# ADR-0013: One tablet at a time; the tablet whose user asks takes over

- Status: Accepted. Extended by [ADR-0014](0014-several-tablets.md): several tablets at once, behind
  a setting; with it off, or beyond its limit, this decision applies.
- Date: 2026-12-08

## Context
The host has one pen, so it serves one tablet at a time. A tablet that connected during another
tablet's session used to wait in a queue of one until that session ended, with no word on why. With
an Android tablet and an iPad paired to the same computer, the second one hung at "Connecting…"
while the first one's app was open. Cable links didn't reach the other tablets at all while a
session ran, so an iPad on `usbmuxd` (which only connects when the computer dials it) could not get
the computer even by asking.

The maintainer wants both tablets usable, and eventually at the same time if possible. Two sessions
at once would need a pen, a picture and a display choice per tablet on the host: a much larger
change, left open.

## Decision
- The tablet whose user asks for the computer (taps it in the list, scans its code) takes it over.
  The host tells the tablet in session who took over (`TakenOver`, protocol 0.6) and ends its
  session completely before starting the new one.
- Connections an app makes on its own (waiting for the cable on the home screen, reconnecting,
  moving onto the cable) never take over: they hear at once who is using the computer (`InUse`)
  and give up. So a tablet that lost the computer doesn't take it back by itself, and two tablets
  can't trade it in a loop.
- The host asks only when another tablet is in session, so the usual connection costs no extra
  round trip. Apps before 0.6 can't say whether their user asked: they get `Busy` at once, unless
  they pair with the code on screen.
- Every connection authenticates on its own task within 5 s, also while a session runs; at most
  one unpaired peer at a time, so strangers can't crowd paired tablets out.
- While a session runs, the cable links still dial the other paired tablets, each at most every
  3 s, so a tap on an iPad on the cable can take over.

## Consequences
- + A tap always gets the computer within about a second (a few seconds over `usbmuxd`), and the
  other tablet says why its session ended.
- + Background connections learn who is using the computer instead of hanging.
- The tablet that lost the computer goes back to its home screen, which says who is using the
  computer now (the core words it: `Session::taken_over_notice`). Its keeper stops; the app never
  takes the computer back on its own, also not when it brings back a pad after the system stopped
  it (`Client::reconnect` doesn't take over).
- − Over Wi-Fi that tablet stays off until its user taps again, also after the other tablet
  leaves. On a cable it waits on its home screen: while the other tablet is in session it hears
  `InUse` and gives up; once the computer is free again, the computer dials it like any paired
  tablet on the cable and it gets the computer without a tap.
- − Idle tablets on a cable answer a handshake every few seconds while another one draws.
- Two tablets at once (each with its own pen and picture) remains possible later: sessions are now
  placed by one decision in the accept loop, where a second slot would go.

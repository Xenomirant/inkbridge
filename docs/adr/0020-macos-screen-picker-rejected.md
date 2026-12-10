# ADR-0020: macOS keeps capturing directly, not through the system picker

- Status: Rejected (2026-12-10): the picker was built and tried, then removed
- Date: 2026-12-10

## Context
On macOS the host captures a display directly with ScreenCaptureKit (`SCShareableContent` and a
display filter). That needs the Screen Recording permission, and since macOS 15 the system warns
that the app "is requesting to bypass the system private window picker and directly access your
screen and audio", and asks again from time to time. The warning reads as alarming for a tool that
only mirrors a screen to the user's own tablet.

macOS 14 added a system picker (`SCContentSharingPicker`): the user chooses a display, and the app
gets a content filter for it, without the Screen Recording permission. We tried it as the default
for the desktop app, with direct capture as an Advanced option (branch `picker-experiment`,
2026-12-10):
- A test app without the permission captured a display chosen in the picker, and the same choice
  started later captures after the first stopped.
- In the app, with the TB331FC, the first picture waited for a pick at the Mac, and a reconnect
  reused it.
- With the iPad switching between the built-in and the external display, a new pick **cancelled
  the earlier one**: capture of the display picked before failed with "The user declined TCCs for
  application, window, display capture", and the picker came back at every switch.

## Decision
Keep direct capture with the Screen Recording permission. Don't use the picker.

1. Choices don't last. Only the latest one is valid, so switching displays, two tablets on two
   displays, or the extra screen would each need a pick at the Mac, and some switches fail.
2. A pick is needed after every start, which breaks start at login and unattended reconnects, the
   point of the host running in the background.
3. Two ways to capture would be two paths to keep working, for a warning that appears once and
   then from time to time.

The warning is explained instead (`docs/install.md`): Inkbridge captures only the display shown on
the tablet, no audio, sends it encrypted only to paired tablets and stores nothing.

## Consequences
- + One capture path. The tablet chooses any display, the extra screen and several tablets work
  without anyone at the Mac.
- − macOS's "bypass the private window picker" warning stays, at the first capture and when macOS
  asks again.
- Revisit if macOS lets one app keep several picked displays at once, or keep a choice across
  restarts.

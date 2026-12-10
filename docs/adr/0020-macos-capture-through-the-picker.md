# ADR-0020: macOS captures the screen chosen in the system picker

- Status: Accepted (2026-12-10)
- Date: 2026-12-10

## Context
On macOS the host captured a display directly with ScreenCaptureKit (`SCShareableContent` and a
display filter). That needs the Screen Recording permission, and since macOS 15 the system also
warns that the app "is requesting to bypass the system private window picker and directly access
your screen and audio", and asks again from time to time. For a tool that only mirrors a screen to
the user's own tablet that warning reads as alarming, and it is the one permission on the default
path the user can't understand from what they did.

macOS 14 added a system picker (`SCContentSharingPicker`): the user chooses a display, and the app
gets a content filter for it. A test app on macOS 27.2 (2026-12-10), without the Screen Recording
permission, showed:
- a display chosen in the picker is captured without the permission and without any prompt;
- the same filter starts a new capture after the first one stopped (a dropped session) and after
  the picker was made inactive, so one choice lasts while the process runs;
- a filter can't be saved: after a restart the user chooses again.

Which display a filter shows (`SCContentFilter.includedDisplays`) is available from macOS 15.2.

## Decision
1. **The picker by default.** The desktop app captures on macOS 15.2 or later only displays the user
   chose in the system picker. When a tablet needs a picture of a display not chosen yet, the host
   shows the picker (single display) and the tablet waits for the picture; the app's window says
   which display to choose. Each choice is kept, by display, until the host stops.
2. **Direct capture as an Advanced option** ("Capture the screen without asking", setting
   `direct_capture`, off by default): today's capture with the Screen Recording permission, so the
   host starts showing the screen with nobody at the Mac. `inkbridge-host` from a terminal or as a
   background agent always captures directly: it has no window to show the picker from, and is
   already the opt-in way to run the host.
3. **Declining.** Cancelling the picker or stopping the sharing in the menu bar's screen-sharing
   item leaves that tablet without a picture, and the host doesn't ask again until the tablet asks
   anew (it chooses a display or connects again). The pen keeps working.
4. **Older macOS** (12.3 to 15.1) captures directly, as before: without `includedDisplays` the
   host can't tell which display a choice is.
5. The picker sits behind the macOS `ScreenSource` backend; the host sees only that capture is
   waiting for the user (`CaptureError::NotChosen`), which the fake backend can return too.

## Consequences
- + The default path needs no Screen Recording permission and shows no "bypass" warning. macOS
  shows its own screen-sharing indicator while a choice is in use.
- + The Advanced option keeps unattended use (start at login, reconnect without a pick, the
  terminal and background host) for those who want it, with the permission explained.
- − After the app starts, the first tablet waits until someone picks a display at the Mac. A tablet
  that switches to a display not picked yet waits again.
- − If the user picks another display than the one the tablet asked for, the picker comes back
  for the one asked for; the window names it.
- − Two ways to capture on macOS to keep working. The direct one stays the only way on older macOS.

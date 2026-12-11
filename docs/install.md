# Installing Inkbridge (alpha)

Alpha builds are on the [Releases page](https://github.com/Xenomirant/inkbridge/releases). They are for
testing: please [report](https://github.com/Xenomirant/inkbridge/issues/new/choose) what doesn't work,
with the computer, the tablet and the log (see [the end of this page](#reporting-a-problem)).

You need two things: **Inkbridge on the computer** and **the Inkbridge app on the tablet**.

## On the computer

### Windows 10/11
1. Download `Inkbridge_<version>_x64-setup.exe` and run it. It installs for your user only and
   doesn't ask for administrator rights.
2. The build isn't signed by Microsoft yet, so SmartScreen may say "Windows protected your PC": click
   **More info**, then **Run anyway**.
3. If Windows Firewall asks about Inkbridge, you can choose either answer: Inkbridge works without
   the exception. Where the tablet can't reach the computer, the tablet shows a short code after a
   few seconds; type it in the Inkbridge window's pairing section (or run
   `inkbridge-host --tablet-code CODE`), and the computer connects to the tablet instead.

The installer also puts the command-line host, `inkbridge-host`, beside the app and on your PATH
(in terminals opened afterwards). For a silent install add `/S`.

The tablet as an extra screen needs a display driver: **Advanced → Install the driver…** in the
Inkbridge window (asks for administrator rights once). It gives two tablets an extra screen each.
A driver installed by an older Inkbridge is moved to two screens by the first extra screen after
the update: the driver restarts once, and Windows records that as a driver crash, which is
expected.

### macOS 12.3 or later (Apple silicon)
1. Download `Inkbridge_<version>_aarch64.dmg`, open it and drag Inkbridge to Applications.
2. The build isn't notarised by Apple yet, so macOS refuses to open it the first time. Open
   **System Settings → Privacy & Security**, scroll down and click **Open Anyway** next to
   Inkbridge.
3. Inkbridge lives in the menu bar. macOS asks for two permissions:
   - **Screen Recording**, when the tablet connects: to show this screen on the tablet;
   - **Accessibility**, when you first use the pen: to move the pointer and draw.

   macOS 15 and later also warn that Inkbridge "is requesting to bypass the system private window
   picker and directly access your screen and audio", and ask again from time to time. That is
   expected: Inkbridge captures a whole display so the tablet can switch displays and reconnect
   with nobody at the Mac. It captures only the display shown on your tablet, no audio, sends it
   encrypted only to your paired tablets and stores nothing (ADR-0020).

Each alpha build counts as a new app for these permissions. If the pen or the picture stops working
after an update, remove Inkbridge from both lists in **System Settings → Privacy & Security** and
allow it again.

Intel Macs aren't covered by the alpha builds yet.

### Linux
Download `Inkbridge_<version>_amd64.AppImage`, make it executable (`chmod +x`) and start it, or
install the `.deb` package on Debian and Ubuntu. Both need a distribution from 2024 or newer (for
example Ubuntu 24.04, Debian 13 or Fedora 40), with PipeWire.

- On Wayland, the desktop asks once to share the screen and control the pointer: allow it.
- Without setup, the pen works as a mouse. For pressure and tilt, run the one-time setup from the
  command-line host (`inkbridge-host_linux.tar.gz` on the release page):
  `./inkbridge-host --setup-uinput`. It asks for your password and changes two files, explained
  in [linux.md](linux.md).

## On the tablet

### Android 11 or later
Download `Inkbridge_android.apk` on the tablet and open it. Android asks to allow installing apps
from your browser or file manager: allow it for this install. Later alpha builds install over this
one, and your paired computers stay.

If Android says the app conflicts with an existing package, the installed app was built by
someone else (for example from the source code): uninstall it first, then pair again.

### iPad
Not in the alpha builds yet. The iPad app can be built and installed from Xcode with a free Apple
ID: see [apps/ios/README.md](../apps/ios/README.md).

## Pairing
1. In Inkbridge on the computer, click **Pair a tablet**. A QR code appears.
2. In the app on the tablet, tap **Pair with a computer** and scan it.
3. Draw. Next time, tap the computer in the tablet's list.

## Without the window: the command line, agents, start at login
Everything above also works from a terminal, and Inkbridge can run in the background from login
with no window at all: `inkbridge-host --install-service`, then `inkbridge-host --pair`. The
commands print JSON with `--json`, so a script or an AI agent can set Inkbridge up for you. See
[agents.md](agents.md). The app and the command line share settings and pairings, and only one of
them runs at a time: opening the app takes over from the background host.

## Wi-Fi or USB cable
Wi-Fi works when the computer and the tablet are on the same network. A USB cable gives a steadier
picture and lower latency, and a running session moves onto the cable when you plug it in.

- **Android tablet, Windows or Linux:** plug the cable in and turn on **USB tethering** in the
  tablet's settings. On Windows, if your internet now goes through the tablet, use
  **Advanced → Keep internet traffic off the tablet**.
- **Android tablet, macOS:** macOS has no driver for Android tethering. Turn on
  **Advanced → USB without tethering (adb)**, which needs USB debugging on the tablet and Android's
  `adb` tool on the Mac.
- **iPad:** plug it in; Inkbridge finds it by itself. On Windows this needs Apple's device support
  (the Apple Devices app or iTunes).

Plug the tablet into the computer itself, not into a USB-C adapter or dock that also drives a
monitor. When the display layout changes (an extra screen added or removed, a display chosen),
such an adapter can reset its USB ports. The tablet then drops off the cable for a moment and the
picture flickers while Inkbridge moves to Wi-Fi and back.

## When something doesn't work

| What you see | What to try |
|---|---|
| The tablet doesn't find the computer | Both on the same network? If the tablet shows a code, type it on the computer (pairing section of the Inkbridge window, or `inkbridge-host --tablet-code CODE`). Some networks at universities, hotels and offices keep devices apart completely: then use the USB cable, or the phone's hotspot for both. |
| The picture shows, but the pen does nothing | macOS: the Accessibility permission (see above). Linux: the pen works as a mouse until the setup above. |
| The pen draws on Windows, but without pressure (Krita and other apps that use WinTab) | Inkbridge makes a Windows pen, which WinTab doesn't see. In Krita: Settings → Configure Krita → Tablet settings → **Windows 8+ Pointer Input (Windows Ink)**, then restart Krita, and use a brush whose size or opacity follows pressure. Other apps have a similar "Windows Ink" switch. |
| The tablet shows a black screen | macOS: the Screen Recording permission. Linux on Wayland: allow screen sharing when asked. |
| The picture stutters or lags | Wi-Fi interference: try the USB cable, or a 5 GHz network. The status at the top of the pad shows the latency; tap it for details. |
| The picture flickers on the cable when the displays change | The tablet is plugged into an adapter or dock that also drives a monitor: plug it into the computer itself (see "Wi-Fi or USB cable"). |
| Two fingers don't zoom on macOS | Pinching works in apps that zoom with Ctrl + scroll (Krita, Inkscape, Rnote, GIMP, browsers), not in Preview, Safari or Maps. |

## Reporting a problem
Open an [issue](https://github.com/Xenomirant/inkbridge/issues/new/choose) with the computer and
its OS version, the tablet and its Android version, and what happened. The computer's log helps a
lot, `inkbridge.log` (and `inkbridge.log.1`, the older part) in:

- Windows: `%APPDATA%\Inkbridge\Inkbridge\config`
- macOS: `~/Library/Application Support/org.Inkbridge.Inkbridge`
- Linux: `~/.config/inkbridge`

At its normal level the log has no screen content and no keystrokes. It does have your computer's
and tablet's names: edit them out if you prefer.

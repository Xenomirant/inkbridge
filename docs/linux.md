# Inkbridge on Linux

Status: **X11 and Wayland sessions supported** (screen capture, H.264 with VA-API hardware encoding or
openh264 software fallback, pen with pressure via uinput, a no-setup pointer fallback on Wayland, USB
tethering). Wayland and VA-API are implemented and unit-tested; the VA-API encoder is verified on an
NVIDIA RTX 5060 through Mesa `d3d12` on WSL (the stream decodes with correct colours). End-to-end
validation on a real desktop (GNOME and KDE, Intel and AMD GPUs) is pending.

## Wayland: screen sharing permission

On Wayland, applications can't read the screen by themselves. At startup the host asks the desktop
through **xdg-desktop-portal**; GNOME, KDE and wlroots desktops show a dialog asking which monitor to
share. Inkbridge asks for persistent permission and stores the desktop's *restore token* in
`~/.config/inkbridge/` (`wayland-screencast-token` or `wayland-remote-desktop-token`), so the dialog
appears only the first time. You can revoke it in the desktop's privacy settings at any time.

Frames arrive over PipeWire only when the screen changes (the cursor is drawn into them).

## Pen input

### With pressure: the uinput option (one-time, optional)

Linux delivers real pen input (pressure, tilt, eraser, buttons) to applications such as Krita, GIMP,
Xournal++ and browsers from a *virtual tablet* created through `/dev/uinput`. That device node is root-only by
default, so Inkbridge needs a one-time permission:

```sh
inkbridge-host --setup-uinput        # asks for your password once (pkexec)
inkbridge-host --remove-uinput-setup # undo
```

What it changes, exactly:

| File | Content | Why |
|---|---|---|
| `/etc/udev/rules.d/60-inkbridge-uinput.rules` | `KERNEL=="uinput", SUBSYSTEM=="misc", TAG+="uaccess", OPTIONS+="static_node=uinput"` | Lets the **logged-in desktop user** (systemd-logind's `uaccess`, the same mechanism that grants your webcam) open `/dev/uinput`. Other users and remote logins get nothing. |
| `/etc/modules-load.d/inkbridge-uinput.conf` | `uinput` | Loads the uinput module at boot. |

### Without setup (Wayland): pointer only

Without uinput access, a Wayland host also asks the portal for **remote control of the pointer**, in the
same dialog as screen sharing. The pen then works like a mouse: hover moves the pointer, touching holds
the left button, two-finger scrolling uses smooth scroll (the gesture ends when the fingers lift and
inertia stops). Where the desktop offers it, the same dialog also grants the **touchscreen**, and pinches
reach apps as real multi-touch, so they zoom natively (Firefox, image and PDF viewers; GNOME Shell itself
has no pinch-zoom). The dialog also grants the **keyboard** for typing from the tablet. A permission
saved by an older version covers fewer devices: the host asks once more, and if the desktop still
grants fewer it writes `wayland-fewer-devices` in the config directory and stops asking. It has **no pressure or tilt**: the portal has no stylus events yet. libei's tablet interface
will add them once compositors support it.

On X11 without uinput there is no pen input; run `--setup-uinput`.

## The tablet as an extra screen (GNOME)

Choose "Use this tablet as an extra screen" in the tablet's display menu. The host asks the
screen-cast portal for a **virtual monitor** (source type `VIRTUAL`) of the tablet's picture size, in
a remote-desktop session of its own; GNOME adds it next to the other monitors (`Meta-0`) and removes
it when the host leaves it (15 s after the tablet disconnects, as on the other hosts). The desktop
asks once per tablet: each tablet's token, in `wayland-extra-screen-token-<start of the tablet's
fingerprint>`, skips the dialog later. A restore token is used up when it is restored, so tablets
can't share one. A token saved by an older host (`wayland-extra-screen-token`) goes to the first
tablet that asks. While the dialog waits, other tablets' sessions and the pen go on. Needs no driver
and no private interface; desktops whose portal lacks virtual sources don't offer the menu entry.

- **With the uinput option** the pen keeps its pressure there. Each extra screen gets a virtual pen
  and touchscreen of its own ("Inkbridge Pen (extra screen)", product ids `0005` and `0006`, the
  next screen at once "… (extra screen 2)", `0007` and `0008`, and so on, up to 8 screens), made the
  first time a tablet shows a screen at that place. The next screen there reuses them. They are
  freed when the host next hears from a session after that screen is gone, and when it exits. The
  host tells the virtual monitors apart by the connector each one adds (one is added at a time).
  On a desktop without Mutter's display config it doesn't look for one, so the screen comes as fast
  as before. When a tablet shows an extra screen, the host points GNOME's mapping
  (`org.gnome.desktop.peripherals.tablet` / `.touchscreen`) of each extra screen's pair at its
  virtual monitor (`…/tablets/494b:0005/`, `…/touchscreens/494b:0006/`, …) and of the main pair at
  the primary monitor (`…/tablets/494b:0001/`, `…/touchscreens/494b:0002/`). A place whose screen
  is gone is left out. This runs `gdbus` and
  `gsettings` on a thread of its own, never on the pen thread. Moving the pen between the displays
  then only switches the pair, with no new mapping, so two tablets can take turns without a delay.
  The host resets the mappings when it exits.
- **Without it**, input goes to the extra session, but xdg-desktop-portal (1.21 and, as of
  2026-11, upstream) refuses every absolute position on a virtual stream with "Invalid position":
  `check_position()` compares against the stream's size, which backends don't report for virtual
  streams ([#2077](https://github.com/flatpak/xdg-desktop-portal/issues/2077), fix pending in
  [#2078](https://github.com/flatpak/xdg-desktop-portal/pull/2078)). Taps and keys work there;
  moving the pointer and touch don't, until that fix ships.

## Several tablets at once

With the host setting "Several tablets at once" (ADR-0014), each tablet has its own session. On
Wayland the portal gives the host one stream of the main display. Every tablet that shows the main
display reads that one stream: one capture, opened when the first tablet starts there and dropped
with the last, keeps the newest frame, and each tablet cuts its own part out of it at its own pace
(`ib-capture/src/shared.rs`). A tablet alone there costs what it did before. With two, each copies
its part of every frame it takes. On X11 every session captures the main display on its own, as on
macOS and Windows, and the rest of this section doesn't apply. Each tablet that asks gets an extra
screen of its own (ADR-0014 step 7): a virtual monitor in a portal session of its own, with the
tablet's own token and, with uinput, its own pen and touchscreen.

## Hardware encoding (VA-API)

When the GPU's VA-API driver can encode H.264 (Intel `iHD`/`i965`, AMD `radeonsi`, Mesa `d3d12` on
WSL), the host uses it at the tablet's full resolution. Low-latency settings: I/P frames only, one
reference frame, CBR with about two frames of buffering, no periodic keyframes. Otherwise it falls back to
openh264 (software, resolution capped for speed). The host log says which one runs.

The encoder opens `/dev/dri/renderD*`; desktop sessions grant the logged-in user access automatically.
If the driver produces errors or empty output three times in a row, the host switches to openh264 for
the rest of the run, and every session shows this as a problem (window, tray, command line) whose fix
is a restart.

### WSL (developers)

Mesa's `d3d12` driver forwards to the Windows GPU. It needs three things:

- membership in the `render` group: `sudo usermod -aG render,video $USER`, then `wsl --shutdown`;
- `GALLIUM_DRIVER=d3d12`, because WSL's render node belongs to `vgem` and Mesa doesn't pick `d3d12` for it
  on its own (otherwise: `d3d12_drv_video.so init failed`);
- on PCs with two GPUs, `MESA_D3D12_DEFAULT_ADAPTER_NAME=NVIDIA` (or `AMD`) to choose the discrete one.
  Mesa 26.0 on an Intel iGPU accepted encode jobs but produced no output; the host then falls back to
  software.

Hardware test: `GALLIUM_DRIVER=d3d12 MESA_D3D12_DEFAULT_ADAPTER_NAME=NVIDIA cargo test -p ib-encode
--features vaapi -- --ignored`.

## USB connection

Turn on **USB tethering** on the tablet and open Inkbridge there. The host finds the tethering interface
(kernel driver `rndis_host` or `cdc_ncm`), reads the tablet's address from the routing table (it is the
interface's gateway) and connects to it. Nothing needs configuring on Linux.

## Building

```sh
sudo apt install libpipewire-0.3-dev libspa-0.2-dev libva-dev libclang-dev pkg-config
cargo build --release -p ib-host
```

Wayland (`wayland`) and VA-API (`vaapi`) are default features of `ib-host`. Use
`cargo build -p ib-host --no-default-features` for an X11-only, software-encoding build that needs no
system packages. The libva bindings are generated from the installed headers at build time; libva keeps
its ABI stable, so the binary also runs with newer libva.

## Validating on real hardware

`inkbridge-host --self-test [REPORT]` checks what CI can't: the VA-API encoder (60 frames encoded,
decoded independently and colour-checked), the desktop's screen-sharing and remote-control permission,
PipeWire frames (also run through the encoder), the pointer, and uinput access. It writes a plain-text
report and the last captured frame (`capture.ppm`).

For a live-USB session, `tools/linux-validation/make-kit.sh` builds a kit folder (`target/linux-kit/inkbridge`)
to copy onto the stick: the host binary, `run.sh` (system facts → self-test → tablet in pointer mode →
tablet with pressure, with yes/no questions recorded) and the pen test page. Build it on the same Ubuntu
release as the live system.

## Status table

| Feature | X11 | Wayland |
|---|---|---|
| Screen capture | ✅ MIT-SHM + DAMAGE (frames only on change) | ✅ portal + PipeWire (frames only on change), restore token |
| Hardware encoding | ✅ VA-API (CPU upload) | ✅ VA-API (CPU upload; DMA-BUF zero-copy later) |
| Software encoding | ✅ openh264 fallback | ✅ same |
| Pen with pressure | ✅ uinput (after `--setup-uinput`) | ✅ uinput (after `--setup-uinput`) |
| Pen without setup | — | ✅ pointer only (RemoteDesktop portal) |
| Two-finger scroll | ✅ uinput hi-res wheel | ✅ uinput, or portal smooth scroll |
| Pinch-zoom in apps | ✅ uinput touchscreen | ✅ uinput touchscreen, or portal touchscreen (no-setup path) |
| Extra screen | — | ✅ GNOME virtual monitor (pressure with uinput; no-setup path limited, see above) |
| Keyboard from the tablet | ✅ uinput keyboard (US-layout text) | ✅ uinput keyboard, or the portal keyboard (no-setup path) |
| USB (tethering) | ✅ | ✅ |

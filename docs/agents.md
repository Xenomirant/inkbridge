# Setting up Inkbridge with an agent, a script, or no window at all

Everything Inkbridge does on the computer can be set up and run from the command line, with
machine-readable output, and run in the background from login without ever opening a window
(ADR-0016). This is for coding agents (Claude Code and similar), computer-use agents, provisioning
scripts, and people who prefer a terminal. The desktop app works alongside it: both use the same
settings, pairings and log, and only one host ever runs.

Everything below is per user and needs no admin rights.

## What a person still does
- **Install the tablet app** on the tablet (Android: the APK; iPad: the app).
- **Pair:** point the tablet app at the pairing QR code (`--pair` writes it as a page, see below).
  The iPad app also takes the code pasted as text; the Android app scans it.
- **macOS, once:** allow Screen Recording and Accessibility for `inkbridge-host` (System Settings >
  Privacy & Security). A background host can't click those for you; `--status` names what is
  missing.
- **Linux on Wayland, once:** confirm the desktop's screen-sharing dialog. Inkbridge keeps the
  desktop's restore token afterwards, so later starts are silent.
- **Optional extras that ask for admin once:** the Windows extra-screen driver
  (`--install-virtual-display`), the USB routing fix, Linux pen pressure (`--setup-uinput`).

## 1. Install
**Windows:** run the installer silently. It installs for the current user into
`%LOCALAPPDATA%\Inkbridge` (the app, `inkbridge-host.exe` and `inkbridge-hostw.exe`) and puts that
folder on the user's PATH for new terminals:
```powershell
.\Inkbridge_0.1.0_x64-setup.exe /S
& "$env:LOCALAPPDATA\Inkbridge\inkbridge-host.exe" --status
```
From source: `cargo build --release -p ib-host --bins; .\tools\install-dev-host.ps1` (installs to
`%LOCALAPPDATA%\Programs\Inkbridge`), or the installer itself with `.\tools\build-desktop.ps1`.

**macOS:** the app bundle carries the host at `Inkbridge.app/Contents/MacOS/inkbridge-host`
(`tools/build-desktop.sh`). From source: `cargo build --release -p ib-host` and copy
`target/release/inkbridge-host` somewhere stable, e.g. `~/.local/bin`. The background host keeps
the path it was installed from, so don't run `--install-service` from a build folder.

**Linux:** from source as on macOS (`docs/linux.md` lists the build packages), or the app's
package from `tools/build-desktop.sh`.

## 2. Run it in the background from login
```sh
inkbridge-host --install-service --json
```
This registers the background host for the user and starts it now:

| OS | How it starts at login |
|---|---|
| Windows | `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, value "Inkbridge background host", running `inkbridge-hostw.exe --background` (no console window) |
| macOS | LaunchAgent `~/Library/LaunchAgents/org.inkbridge.host.plist` in the GUI session; restarted if it crashes |
| Linux | systemd user unit `~/.config/systemd/user/inkbridge.service`, tied to `graphical-session.target`, restarted on failure; without systemd an XDG autostart entry |

Undo with `inkbridge-host --remove-service` (it also stops the background host). To run it once
without registering anything: `inkbridge-host --start` (detached) or `inkbridge-host --background`
(in the foreground of the calling process, without output). The log is `inkbridge.log` in the
settings folder (`--status` prints where).

## 3. Pair a tablet
```sh
inkbridge-host --pair --json
```
prints one line at once, then waits until a tablet pairs (at most the code's 5 minutes) and prints
a second line:
```json
{"code":"inkbridge:pair?v=1&a=192.168.1.20:27840&fp=…&s=…","expires_in_s":300,"qr_page":"C:\\Users\\me\\AppData\\Roaming\\Inkbridge\\Inkbridge\\config\\pairing.html"}
{"paired":{"number":1,"name":"Lenovo TB331FC","fingerprint":"…","last_used":1765270000}}
```
Show the person `qr_page` (open it in a browser, or send it) and ask them to scan it in the tablet
app; or hand the `code` to the iPad app. The exit code is 0 once a tablet paired and 1 if none did
(`{"paired":null}`). With `--no-wait` it prints the first line and returns; then poll
`--list-paired --json` for the new tablet.

The code works once and only on the local network or the USB cable; it lets the tablet trust this
computer and vice versa. Treat it like a one-time password.

If the tablet can't reach this computer (a firewall that blocks incoming connections, common on
office and campus networks), the tablet app shows a short **tablet code** after a few seconds, such
as `K7Q4-MZP2`. Ask the person for it and, while pairing is open, run:
```
inkbridge-host --tablet-code K7Q4-MZP2 --json
```
The host dials the tablet and the pairing completes as usual (`{"ok":true}`, exit 0). The code is
only the tablet's address; it needs no admin rights or firewall change. Later connections find the
tablet by themselves at the address it reported.

## 4. Check
```sh
inkbridge-host --status --json
```
```json
{"running":true,
 "host":{"version":"0.1.0","runner":"background","pid":4242,"computer":"DESKTOP-1","port":27840,
         "config_dir":"…","pairing_open":false,"paired":1,
         "tablets":[{"name":"Lenovo TB331FC","fingerprint":"…","link":"usb","transport":"quic"}],
         "problems":[]},
 "start_at_login":{"place":"HKCU\\…\\Run\\Inkbridge background host","program":"…\\inkbridge-hostw.exe"}}
```
- `runner`: `background`, `app` (the desktop app) or `terminal`.
- `problems`: each with `kind`, `summary` and `fix` — what keeps the host from working fully and
  what to do (e.g. a macOS permission). An agent should relay the `fix` to the person.
- Exit code 3 and `{"running":false,…}` when no host runs.

## 5. Settings
```sh
inkbridge-host --settings --json
inkbridge-host --set several_tablets=true --set max_tablets=3 --json
```
The settings live in `settings.json` in the settings folder; the desktop app's Advanced section
shows the same. A running host restarts with new settings at once (connected tablets reconnect).

| Key | Value | Meaning |
|---|---|---|
| `adb` | `true`/`false` | USB through `adb reverse` (needs adb and USB debugging) |
| `several_tablets` | `true`/`false` | several tablets at once, each with its own picture |
| `max_tablets` | number | how many, while `several_tablets` is on (default 2) |
| `encoder` | id or `null` | the video encoder, an `id` from `--list-encoders --json`; `null` = automatic |

## Day to day
| Command | Does |
|---|---|
| `--status` | is it running, which tablets, problems and fixes |
| `--start` / `--stop` / `--restart` | the background host; `--stop` stops whichever host runs |
| `--reload` | restart the running host with the current settings |
| `--list-paired`, `--forget N\|FINGERPRINT\|all` | the paired tablets |
| `--tablet-code CODE` | connect to the tablet showing CODE (it can't reach this computer) |
| `--list-encoders`, `--list-displays` | what `encoder` and `--display` take |
| `--help` | everything |

Add `--json` for one JSON document per line on stdout (logs go to stderr). Exit codes: 0 done,
1 failed (the reason is on stderr, or `{"ok":false,"error":…}`), 2 wrong arguments, 3 not running
(`--status`). `--stop`, `--reload` and `--remove-service` succeed when nothing runs.

## The app and the background host together
- Only one host runs per user. A second one finds the first through its control endpoint: a
  background host started at login leaves quietly if the app already runs; a terminal host says
  which one runs.
- Opening the desktop app stops a running background host and takes over (the person wants the
  window). Quitting the app doesn't bring the background host back until the next login, or
  `inkbridge-host --start`.
- `--status`, `--pair`, `--set` and the rest reach whichever host runs, the app's included.

## The control endpoint (for programs)
The command line talks to the running host over a local endpoint that only the user can open:
`\\.\pipe\inkbridge-control-user-<USERNAME>` on Windows, `$XDG_RUNTIME_DIR/inkbridge.sock` on Linux,
`inkbridge.sock` in the settings folder on macOS. One request and one reply per connection, each
a line of JSON:
```text
→ {"v":1,"cmd":"status"}
← {"ok":true,"data":{…the "host" object above…}}
```
Commands: `status`, `pair` (`data`: `code`, `expires_in_s`), `close-pairing`, `paired`,
`forget` (with `"which":"1"`), `tablet-code` (with `"code":"K7Q4-MZP2"`), `reload`, `stop`. A failed request replies
`{"ok":false,"error":"…"}`. The CLI is the supported interface; the endpoint is versioned (`v`)
for programs that need it.

## A prompt for an agent
> Set up Inkbridge on this computer so my tablet works as a pen display, following
> docs/agents.md in https://github.com/Xenomirant/inkbridge: install it for my user only, make it
> start in the background at login, then pair my tablet: show me the QR page and wait until it
> has paired. Finish with `inkbridge-host --status --json` and tell me about any problem and its fix.

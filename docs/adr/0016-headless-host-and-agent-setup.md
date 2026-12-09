# ADR-0016: One host per user, run by the app, a terminal or in the background, and controllable by agents

- Status: Accepted (2026-12-09)
- Date: 2026-12-09

## Context
The host runs two ways today: the desktop app (Tauri, tray or menu bar, its own `settings.json` and
autostart) and `inkbridge-host` in a terminal (flags only). The user wants (2026-12-09):
- a properly installed Windows app, like the Mac's;
- the command line as a first-class way to set up and run Inkbridge, so that a coding or
  computer-use agent can install it, pair a tablet and have the host start in the background at
  login, without ever opening a window ("agent-native" operating systems);
- the same to keep working with ordinary GUIs on Windows, macOS and Linux.

What blocks that now:
- Only a terminal can run the CLI host; nothing starts it at login without a window. On Windows a
  console program started at login opens a console window.
- Two hosts can run at once (the app and a terminal) and fight over the port and the pen.
- A running host can't be asked anything: its status, a pairing code, to stop, or to take new
  settings. The CLI's `--list-paired`/`--forget` edit files under a running host.
- The settings the app keeps (`settings.json`) aren't the CLI's; the CLI has only flags.
- Nothing prints machine-readable output.

## Decision
1. **One host per user, found by its control endpoint.** Every runner of `Service` (the app, a
   terminal, the background host) serves a local control endpoint: a Unix socket in the user's
   runtime or config directory (owner-only) on macOS and Linux, a named pipe
   `\\.\pipe\inkbridge-control-user-<user>` (first instance only, no remote clients) on Windows. Binding it is
   the single-instance check. No new dependency: tokio has both.
2. **The control protocol** is one JSON request and one JSON reply per connection, versioned:
   `status`, `pair` (opens pairing; replies with the code and the QR as text), `close-pairing`,
   `paired`, `forget`, `reload` (re-read the settings and restart the host), `stop`. Pairing codes
   and fingerprints never leave the user's account (the endpoint is per user, local only).
3. **Shared settings:** `settings.json` moves from the app into `ib-host` (`ib_host::settings`), so
   the app, the background host and `inkbridge-host --set key=value` read and write the same
   file. Flags still override it for one terminal run.
4. **Background host:** `inkbridge-host --background` runs from the settings with no terminal
   output, logging to `inkbridge.log` (the app's log, moved into `ib-host` too). On Windows the
   same program is also built as `inkbridge-hostw.exe` (the Windows subsystem, as `pythonw`/`javaw`)
   so nothing opens a console window. If a host already runs, it exits quietly.
5. **Start at login, per user, no admin:** `inkbridge-host --install-service` registers and starts
   the background host; `--remove-service` undoes it:
   - Windows: the `HKCU\…\Run` key (`inkbridge-hostw.exe --background`);
   - macOS: a LaunchAgent in `~/Library/LaunchAgents` (`launchctl bootstrap gui/<uid>`);
   - Linux: a systemd user unit tied to `graphical-session.target`.
   The app's own "Start with this computer" stays (the tray app at login); both can be on, and the
   second to start finds the first.
6. **The app and the background host:** the app, when started, asks a running background host to
   stop and takes over (the user wants the window); quitting the app doesn't restart it (it comes
   back at the next login). A terminal host, when another runs, says so and exits; `--pair`,
   `--status`, `--stop`, `--reload`, `--list-paired` and `--forget` go to the running host when
   there is one.
7. **For agents:** `--json` on the commands (`--status`, `--pair` with a QR page to show,
   `--list-paired`, `--list-encoders`, `--settings`, `--set`, `--start`, `--stop`, …); documented exit codes; `docs/agents.md` describes the
   unattended setup per OS and what still needs a person (installing the tablet app, scanning or
   typing the code on the tablet, macOS permission prompts, admin prompts for optional extras).
8. **The Windows app:** the Tauri app's per-user NSIS installer ships `inkbridge.exe` (the tray app)
   with `inkbridge-host.exe` and `inkbridge-hostw.exe` beside it (Tauri sidecars, added only when
   bundling: `tools/build-desktop.ps1`/`.sh`), puts that folder on the user's PATH
   (`inkbridge-host --add-to-path`, undone on uninstall) and installs silently with `/S`. macOS and
   Linux bundles carry `inkbridge-host` the same way.

## Consequences
- + An agent can install, pair, configure, start at login and check Inkbridge with plain commands
  and JSON, on any of the three OSes, with no window.
- + The app and the CLI can't run two hosts by accident; the CLI's edits reach the running host.
- + Settings are one file, whoever changes them.
- + Windows: only the host that serves the endpoint cleans up the extra screens a crashed host
  left on the desktop (`ib-host/src/leftovers.rs`), so a starting host can't take a running
  host's extra screen away.
- − A local control endpoint is a new interface to keep compatible (versioned) and secure (per
  user; on Windows a pipe name could be taken first by another local user, who would then answer
  this user's CLI: the CLI then fails or gets wrong answers, but nothing of this user's leaks).
- − macOS: a background `inkbridge-host` needs its own screen-recording and accessibility
  permissions (the app's don't cover it); Linux: the screen-sharing portal still asks the user
  unless it restores an earlier choice. Both are written in `docs/agents.md`.

## Order
1. Settings and the log in `ib-host`; the control endpoint and protocol with tests.
2. The CLI: `--background`, `--status`, `--stop`, `--reload`, `--set`, `--settings`, `--json`,
   pairing through the running host, `--install-service`/`--remove-service`; `inkbridge-hostw`.
3. The app serves the endpoint and takes over from a background host.
4. The Windows installer with the CLI beside the app, built and installed on the Windows PC.
5. `docs/agents.md`, `docs/install.md`, status and plan.

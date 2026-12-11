# ADR-0019: The client core logs through the app

- Status: Accepted (2026-12-10)
- Date: 2026-12-10

## Context
The client core (`ib-ffi`, ADR-0010) decides how a tablet connects: the network or the cable,
reconnecting, moving onto the cable. It and the crates under it log through `tracing`, but on the
tablets nothing received those lines: neither the iPad's system log nor logcat showed anything from
the core. On 2026-12-10 the iPad on USB didn't come back after the computer's host restarted, and
the computer's log showed only that the iPad accepted its connections and never answered. Three
guesses were wrong before the tablet's side could be seen. With the core's lines in the iPad's log,
the cause showed in one run: the reconnect dialled the iPad's own cable port, which ended its wait
for the computer.

## Decision
1. **A foreign trait for the log.** The core exports `LogSink` (`log(level, target, message)`),
   which each app implements, and `set_log_sink(sink, level)`, which installs a `tracing`
   subscriber handing each event to it. The core's crates log at the level asked for, the libraries
   under them (TLS, QUIC) only from warnings up. Only the first call takes effect.
2. **The apps write to the platform log.** The iPad app: `os.Logger`, subsystem
   `org.inkbridge.ipad`, category `core`, at notice level so the lines are kept and reach a
   computer's `idevicesyslog` or Console.app. The Android app: logcat, tag `InkbridgeCore`. Debug
   builds log the core's debug lines, release builds from info up.
3. **What is logged:** connection setup and teardown: which link answered, why connecting or
   listening failed, a session closing and letting its link go. Since 2026-12-11 also one summary
   of the picture's latency every 10 s while frames are shown (the overlay's figures over the
   period), so measuring needs only the tablet's log. Never the pen or video paths per sample or
   frame, never pairing codes or keys. Lines may hold computer names, addresses and fingerprints, so the iPad
   logs them as public: they say which computer and which address failed.

## Consequences
- + Why a tablet doesn't connect can be read on the tablet, with no debugger:
  `idevicesyslog -p Inkbridge` for an iPad on a Mac's cable, `adb logcat -s InkbridgeCore` for
  Android.
- + One mechanism for both apps and any later client; the core needs no platform code for it.
- − `tracing-subscriber` is now part of the mobile library (already in the workspace for the host).
- − The log holds the names and addresses of paired computers, as the apps' own screens do.

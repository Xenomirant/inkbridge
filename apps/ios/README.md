# Inkbridge for iPad

The iPad client: the computer's screen on the iPad, Apple Pencil input back (pressure, tilt, hover,
barrel roll on Pencil Pro), two-finger scrolling, the display menu and the keyboard. Wi-Fi like the
Android app; over a USB cable the computer dials the iPad through `usbmuxd` (built into macOS; the
"Apple Devices" app on Windows; `usbmuxd` on Linux).

## Build and run
Needs Xcode (Mac App Store), rustup and [XcodeGen](https://github.com/yonaskolb/XcodeGen)
(`brew install xcodegen`).

```sh
./build-core.sh      # Rust core for iPad + simulator, Swift bindings (again after core changes)
xcodegen             # writes Inkbridge.xcodeproj
open Inkbridge.xcodeproj
```

In Xcode, pick your team under Signing & Capabilities (a free Apple ID works; the install then
lasts 7 days), connect the iPad, turn on Developer Mode on it when asked (Settings > Privacy &
Security), and run. Distribution is through GitHub only for now (`docs/plan.md`).

## Tests
Unit tests for the app's pure parts (`InkbridgeTests`) run in an iPad simulator, after
`./build-core.sh` and `xcodegen`; CI runs them the same way:

```sh
./test.sh                                    # the first iPad simulator of the newest iOS
INKBRIDGE_SIMULATOR="iPad (A16)" ./test.sh   # or a name or UDID from `xcrun simctl list`
```

`simctl` also lists simulator runtimes that came with other installed Xcodes, so `./test.sh` skips
runtimes newer than the selected Xcode's iOS Simulator SDK. `./pick-simulator-test.sh` checks that
choice (it needs only `jq`).

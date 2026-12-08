#!/bin/bash
# Runs the app's unit tests (InkbridgeTests) in an iPad simulator. Run
# ./build-core.sh and xcodegen first. Takes the first available iPad
# simulator of the newest iOS that the selected Xcode can run (see
# pick-simulator.sh). INKBRIDGE_SIMULATOR=<name or UDID> picks one. Extra
# arguments go to xcodebuild.
set -euo pipefail
cd "$(dirname "$0")"

device=${INKBRIDGE_SIMULATOR:-}
if [ -z "$device" ]; then
  sdk=$(xcrun --sdk iphonesimulator --show-sdk-version)
  devices=$(xcrun simctl list devices available --json)
  device=$(./pick-simulator.sh "$sdk" <<< "$devices")
fi
if [ -z "$device" ]; then
  echo "No iPad simulator with iOS $sdk or older is available. These are:" >&2
  xcrun simctl list devices available >&2
  exit 1
fi
if [[ $device =~ ^[0-9A-Fa-f-]{36}$ ]]; then
  destination="platform=iOS Simulator,id=$device"
else
  destination="platform=iOS Simulator,name=$device"
fi
echo "Testing on: $destination"
xcodebuild -project Inkbridge.xcodeproj -scheme Inkbridge -destination "$destination" \
  CODE_SIGNING_ALLOWED=NO test "$@"

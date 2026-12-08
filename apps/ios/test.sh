#!/bin/bash
# Runs the app's unit tests (InkbridgeTests) in an iPad simulator. Run
# ./build-core.sh and xcodegen first. Takes the first available iPad
# simulator of the newest iOS; INKBRIDGE_SIMULATOR=<name or UDID> picks
# one. Extra arguments go to xcodebuild.
set -euo pipefail
cd "$(dirname "$0")"

device=${INKBRIDGE_SIMULATOR:-}
if [ -z "$device" ]; then
  # Runtimes are keyed like com.apple.CoreSimulator.SimRuntime.iOS-18-2.
  device=$(xcrun simctl list devices available --json | jq -r '
    .devices | to_entries
    | map(select(.key | test("SimRuntime\\.iOS-[0-9]+(-[0-9]+)*$")))
    | sort_by(.key | capture("iOS-(?<v>[0-9-]+)$").v | split("-") | map(tonumber))
    | reverse
    | [.[].value[] | select(.isAvailable and (.name | startswith("iPad")))]
    | first | .udid // empty')
fi
if [ -z "$device" ]; then
  echo "No iPad simulator is available. These are:" >&2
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

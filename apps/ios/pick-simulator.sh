#!/bin/bash
# Prints the UDID of the first available iPad simulator of the newest iOS
# that the selected Xcode can run, or nothing. Reads
# `xcrun simctl list devices available --json` on stdin and takes the
# iOS Simulator SDK version (`xcrun --sdk iphonesimulator --show-sdk-version`)
# as its argument. simctl also lists runtimes of other installed Xcodes, so
# runtimes newer than the SDK are skipped. Tested by pick-simulator-test.sh.
set -euo pipefail
if [ $# -ne 1 ]; then
  echo "usage: $0 <iOS Simulator SDK version> < simctl-devices.json" >&2
  exit 2
fi
# Runtimes are keyed like com.apple.CoreSimulator.SimRuntime.iOS-18-2.
# Versions are padded to three parts, so 26 and 26.0 compare equal.
jq -r --arg sdk "$1" '
  def version: split("[.-]"; null) | map(tonumber) | (. + [0, 0, 0])[:3];
  ($sdk | version) as $max
  | .devices | to_entries
  | map(select(.key | test("SimRuntime\\.iOS-[0-9]+(-[0-9]+)*$"))
        | .version = (.key | capture("iOS-(?<v>[0-9-]+)$").v | version)
        | select(.version <= $max))
  | sort_by(.version)
  | reverse
  | [.[].value[] | select(.isAvailable and (.name | startswith("iPad")))]
  | first | .udid // empty'

#!/bin/bash
# Tests pick-simulator.sh on fixed simctl lists. Needs only bash and jq.
set -euo pipefail
cd "$(dirname "$0")"

failures=0
check() { # name, SDK version, expected UDID, simctl JSON
  local got
  got=$(./pick-simulator.sh "$2" <<< "$4")
  if [ "$got" = "$3" ]; then
    echo "ok   $1"
  else
    echo "FAIL $1: expected '$3', got '$got'" >&2
    failures=$((failures + 1))
  fi
}

rt=com.apple.CoreSimulator.SimRuntime
# The default Xcode has the 26.6 SDK. A beta Xcode next to it brought iOS 27.0.
list='{"devices": {
  "'$rt'.iOS-26-2": [{"name": "iPad (A16)", "udid": "ipad-26-2", "isAvailable": true}],
  "'$rt'.iOS-26-5": [
    {"name": "iPhone 17", "udid": "iphone-26-5", "isAvailable": true},
    {"name": "iPad Air 13-inch (M3)", "udid": "ipad-26-5", "isAvailable": true}],
  "'$rt'.iOS-27-0": [{"name": "iPad Pro 13-inch (M5)", "udid": "ipad-27-0", "isAvailable": true}],
  "'$rt'.watchOS-26-5": [{"name": "iPad-shaped watch", "udid": "watch", "isAvailable": true}]
}}'
check "skips runtimes newer than the SDK" 26.6 ipad-26-5 "$list"
check "takes the newest runtime the SDK covers" 27.0 ipad-27-0 "$list"
check "an equal version is allowed" 26.5 ipad-26-5 "$list"
check "older SDK falls back to an older runtime" 26.4 ipad-26-2 "$list"
check "no runtime old enough gives nothing" 26.1 "" "$list"
check "a major-only version equals .0" 27 ipad-27-0 "$list"

check "numbers compare as numbers, not text" 26.10 ipad-26-10 '{"devices": {
  "'$rt'.iOS-26-9": [{"name": "iPad (A16)", "udid": "ipad-26-9", "isAvailable": true}],
  "'$rt'.iOS-26-10": [{"name": "iPad (A16)", "udid": "ipad-26-10", "isAvailable": true}]}}'
check "skips unavailable iPads and non-iPads" 26.6 ipad-26-2 '{"devices": {
  "'$rt'.iOS-26-2": [{"name": "iPad (A16)", "udid": "ipad-26-2", "isAvailable": true}],
  "'$rt'.iOS-26-5": [
    {"name": "iPhone 17", "udid": "iphone-26-5", "isAvailable": true},
    {"name": "iPad (A16)", "udid": "ipad-26-5", "isAvailable": false}]}}'
check "skips device-specific runtimes" 27.2 ipad-27-2 '{"devices": {
  "'$rt'.iOS-27-2-iPhone19-4": [{"name": "iPad (A16)", "udid": "odd", "isAvailable": true}],
  "'$rt'.iOS-27-2": [{"name": "iPad (A16)", "udid": "ipad-27-2", "isAvailable": true}]}}'
check "no iPad gives nothing" 26.6 "" '{"devices": {
  "'$rt'.iOS-26-5": [{"name": "iPhone 17", "udid": "iphone-26-5", "isAvailable": true}]}}'

if [ "$failures" -ne 0 ]; then
  echo "$failures check(s) failed" >&2
  exit 1
fi

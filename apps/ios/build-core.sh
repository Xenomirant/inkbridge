#!/bin/bash
# Builds the Rust core (crates/ib-ffi) for the iPad and its simulator as
# build/InkbridgeCore.xcframework, and generates the Swift bindings into
# Generated/. Needs Xcode (the iOS SDK) and rustup. Run it again after the
# core changes.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
cd "$root"
export IPHONEOS_DEPLOYMENT_TARGET=17.0
targets=(aarch64-apple-ios aarch64-apple-ios-sim)
rustup target add "${targets[@]}" >/dev/null
for t in "${targets[@]}"; do
  cargo build --release -p ib-ffi --lib --target "$t"
done

# Bindings come from a build for this Mac (same interface).
cargo build -p ib-ffi --lib
gen=$(mktemp -d)
cargo run -q -p ib-ffi --features bindgen --bin uniffi-bindgen -- \
  generate --library target/debug/libib_ffi.dylib --language swift --out-dir "$gen"
mkdir -p "$here/Generated"
cp "$gen/InkbridgeCore.swift" "$here/Generated/"
headers=$(mktemp -d)
cp "$gen/InkbridgeCoreFFI.h" "$headers/"
# The module map must be called module.modulemap inside an XCFramework.
cp "$gen/InkbridgeCoreFFI.modulemap" "$headers/module.modulemap"

rm -rf "$here/build/InkbridgeCore.xcframework"
mkdir -p "$here/build"
xcodebuild -create-xcframework \
  -library target/aarch64-apple-ios/release/libib_ffi.a -headers "$headers" \
  -library target/aarch64-apple-ios-sim/release/libib_ffi.a -headers "$headers" \
  -output "$here/build/InkbridgeCore.xcframework"
echo "Core ready: $here/build/InkbridgeCore.xcframework"

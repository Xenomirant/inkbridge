#!/bin/sh
# Builds the Inkbridge app's bundles with the command line host inside them
# (ADR-0016): beside the app on Windows (with inkbridge-hostw.exe, for the
# background host) and Linux, in Inkbridge.app/Contents/MacOS on macOS.
# Arguments go to `cargo tauri build`, e.g. --bundles nsis --ci.
# Needs the Tauri CLI: cargo install tauri-cli --locked
# On Windows without Git Bash: tools/build-desktop.ps1.
set -eu
repo=$(cd "$(dirname "$0")/.." && pwd)
cd "$repo"
triple=$(rustc -vV | sed -n 's/^host: //p')
mkdir -p apps/desktop/binaries
case "$triple" in
  *windows*)
    cargo build --release -p ib-host --bins
    for name in inkbridge-host inkbridge-hostw; do
      cp "target/release/$name.exe" "apps/desktop/binaries/$name-$triple.exe"
    done
    config=sidecars.windows.json ;;
  *)
    cargo build --release -p ib-host --bin inkbridge-host
    cp target/release/inkbridge-host "apps/desktop/binaries/inkbridge-host-$triple"
    config=sidecars.json ;;
esac
cd apps/desktop
cargo tauri build --config "$config" "$@"

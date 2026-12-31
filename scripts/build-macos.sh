#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
[[ "$(uname -s)" == Darwin ]] || { echo 'macOS required' >&2; exit 1; }
cd "$ROOT"
cargo build --release --locked
APP="$ROOT/target/macos/OpenTyless.app"
mkdir -p "$APP/Contents/MacOS"
cp macos/Info.plist "$APP/Contents/Info.plist"
cp target/release/opentyless-rs "$APP/Contents/MacOS/opentyless-rs"
xcrun swiftc -swift-version 5 -O -target "$(uname -m)-apple-macosx13.0" macos/OpenTyless.swift macos/MouseShortcuts.swift -o "$APP/Contents/MacOS/OpenTyless" -framework AppKit -framework AVFoundation -framework Carbon
# Pin local updates to the certificate selected for this Mac. If codesign
# cannot use that identity, fail before the installer replaces the running app.
signing_file="${XDG_CONFIG_HOME:-$HOME/.config}/opentyless/macos-signing-identity"
identity="${OPENTYLESS_CODESIGN_IDENTITY:-}"
if [[ -z "$identity" && -f "$signing_file" ]]; then
  identity="$(cat "$signing_file")"
  [[ -n "$identity" ]] || { echo "Empty signing identity: $signing_file" >&2; exit 1; }
fi
codesign --force --sign "${identity:--}" "$APP/Contents/MacOS/opentyless-rs"
codesign --force --sign "${identity:--}" "$APP"
codesign --verify --deep --strict "$APP"
printf 'Built: %s\n' "$APP"

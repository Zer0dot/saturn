#!/usr/bin/env bash
set -euo pipefail
src=$(cd "$(dirname "$0")" && pwd)
app="${1:?destination distribution directory}/libexec/Saturn.app"
shift
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$src/Info.plist" "$app/Contents/Info.plist"
cp "$src/../saturn.svg" "$app/Contents/Resources/saturn.svg"
xcrun swiftc -swift-version 5 -target arm64-apple-macos14.0 -O \
    "$src/main.swift" "$src/Session.swift" "$src/Shortcuts.swift" "$@" -o "$app/Contents/MacOS/Saturn"
codesign --force --timestamp=none -s - "$app"
codesign --verify --strict "$app"

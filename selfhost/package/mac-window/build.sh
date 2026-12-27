#!/usr/bin/env bash
set -euo pipefail
src=$(cd "$(dirname "$0")" && pwd)
app="${1:?destination distribution directory}/libexec/Saturn.app"
shift
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$src/Info.plist" "$app/Contents/Info.plist"
cp "$src/../saturn.svg" "$src/saturn.icns" "$app/Contents/Resources/"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
for unit in health health_store; do
    xcrun clang -target arm64-apple-macos14.0 -std=gnu11 -pthread -O2 -c "$src/../$unit.c" -o "$tmp/$unit.o"
done
xcrun swiftc -swift-version 5 -target arm64-apple-macos14.0 -O \
    -import-objc-header "$src/../health.h" "$tmp/health.o" "$tmp/health_store.o" "$src/Health.swift" \
    "$src/main.swift" "$src/Session.swift" "$src/Shortcuts.swift" "$@" -o "$app/Contents/MacOS/Saturn"
codesign --force --timestamp=none -s - "$app"
codesign --verify --strict "$app"

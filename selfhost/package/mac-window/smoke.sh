#!/usr/bin/env bash
set -euo pipefail
src=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
bash "$src/build.sh" "$tmp/release"
bash "$src/build.sh" "$tmp/test" -D SMOKE "$src/Smoke.swift"
python3 "$src/fixture.py" "$tmp"

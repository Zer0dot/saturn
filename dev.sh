#!/usr/bin/env bash
# Start the Dioxus client dev server and viz-server side by side.
# AMS must already be running at localhost:3000 with the same AMS_SESSION__SECRET.
#
# Usage:
#   export AMS_SESSION__SECRET="your-secret-here"   # must match AMS
#   ./dev.sh

set -euo pipefail

if [ -z "${AMS_SESSION__SECRET:-}" ]; then
  echo "ERROR: AMS_SESSION__SECRET is not set."
  echo "Export it with the same value AMS uses, then re-run."
  exit 1
fi

cleanup() {
  echo ""
  echo "Shutting down..."
  kill $VIZ_PID $DX_PID 2>/dev/null || true
  wait $VIZ_PID $DX_PID 2>/dev/null || true
}
trap cleanup EXIT INT TERM

echo "Starting viz-server on :3100..."
cargo run -p ams-visualizer-server &
VIZ_PID=$!

echo "Starting dx serve on :8080..."
(cd crates/ams-visualizer-client && dx serve --platform web) &
DX_PID=$!

echo ""
echo "  AMS:        http://localhost:3000  (must be running separately)"
echo "  Visualizer: http://localhost:8080"
echo "  viz-server: http://localhost:3100"
echo ""
echo "Press Ctrl+C to stop both."

wait

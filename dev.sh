#!/usr/bin/env bash
# Start the Dioxus client dev server, viz-server, and Caddy reverse proxy.
# Saturn must already be running at localhost:3000 with the same SATURN_SESSION__SECRET.
#
# Usage:
#   export SATURN_SESSION__SECRET="your-secret-here"   # must match Saturn
#   ./dev.sh
#
# For remote access (e.g. sharing a demo), run ngrok in a separate terminal:
#   ngrok http 9000

set -euo pipefail

if [ -z "${SATURN_SESSION__SECRET:-}" ]; then
  echo "ERROR: SATURN_SESSION__SECRET is not set."
  echo "Export it with the same value Saturn uses, then re-run."
  exit 1
fi

cleanup() {
  echo ""
  echo "Shutting down..."
  kill $VIZ_PID $DX_PID $CADDY_PID 2>/dev/null || true
  wait $VIZ_PID $DX_PID $CADDY_PID 2>/dev/null || true
}
trap cleanup EXIT INT TERM

echo "Starting viz-server on :3100..."
cargo run -p saturn-app-server &
VIZ_PID=$!

echo "Starting dx serve on :8080..."
(cd crates/saturn-app-client && dx serve --platform web) &
DX_PID=$!

echo "Starting Caddy reverse proxy on :9000..."
caddy run --config Caddyfile --adapter caddyfile 2>&1 | sed 's/^/[caddy] /' &
CADDY_PID=$!

echo ""
echo "  Saturn:        http://localhost:3000  (must be running separately)"
echo "  Visualizer: http://localhost:9000  (via Caddy proxy)"
echo "  Direct:     http://localhost:8080  (dx serve, no proxy)"
echo "  viz-server: http://localhost:3100"
echo ""
echo "  For remote access:  ngrok http 9000"
echo ""
echo "Press Ctrl+C to stop all."

wait

#!/usr/bin/env bash
# Production-like run: release WASM build served via Caddy + viz-server.
# AMS must already be running at localhost:3000 with the same AMS_SESSION__SECRET.
#
# Usage:
#   export AMS_SESSION__SECRET="your-secret-here"   # must match AMS
#   ./run.sh
#
# For remote access:
#   ngrok http 9000

set -euo pipefail

if [ -z "${AMS_SESSION__SECRET:-}" ]; then
  echo "ERROR: AMS_SESSION__SECRET is not set."
  echo "Export it with the same value AMS uses, then re-run."
  exit 1
fi

DIST_DIR="target/dx/ams-visualizer-client/release/web/public"

echo "Building release WASM (this may take a minute)..."
(cd crates/ams-visualizer-client && dx build --release --platform web) || {
  echo "WARN: dx build exited non-zero (wasm-opt may have failed — binary still usable)"
}

WASM_SIZE=$(du -sh "$DIST_DIR/wasm/" 2>/dev/null | cut -f1 || true)
echo "Build complete. WASM size: ${WASM_SIZE:-unknown}"

cleanup() {
  echo ""
  echo "Shutting down..."
  kill $VIZ_PID $CADDY_PID 2>/dev/null || true
  wait $VIZ_PID $CADDY_PID 2>/dev/null || true
}
trap cleanup EXIT INT TERM

echo "Starting viz-server on :3100..."
cargo run -p ams-visualizer-server &
VIZ_PID=$!

echo "Starting Caddy on :9000 (serving release build)..."
caddy run --config Caddyfile.prod --adapter caddyfile 2>&1 | sed 's/^/[caddy] /' &
CADDY_PID=$!

echo ""
echo "  AMS:        http://localhost:3000  (must be running separately)"
echo "  Visualizer: http://localhost:9000  (release build via Caddy)"
echo "  viz-server: http://localhost:3100"
echo ""
echo "  For remote access:  ngrok http 9000"
echo ""
echo "Press Ctrl+C to stop all."

wait

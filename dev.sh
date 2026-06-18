#!/usr/bin/env bash
# Full dev stack in one command:
#   - Saturn backend in docker (built/run via saturn/scripts/docker-rebuild.sh,
#     ROLE=runtime — self-restarts on canvas import)
#   - viz-server + `dx serve` (hot-reload client) + Caddy on the host
#
# Usage:
#   ./dev.sh [--rebuild]
#     --rebuild   force a fresh backend image+container (otherwise reuse a
#                 running/stopped one; first run always builds)
#
# Secrets come from saturn/.env (same file the container uses) — no need to
# export SATURN_SESSION__SECRET yourself. The host viz-server is given the same
# value so its session cookies verify against the backend's.
#
# The Saturn container is LEFT RUNNING when you Ctrl-C (so its state + the
# import-restart survive). Stop it with `docker stop saturn`.
#
# For remote access (sharing a demo): ngrok http 9000

set -euo pipefail

REBUILD=0
[[ "${1:-}" == "--rebuild" ]] && REBUILD=1

ENV_FILE="saturn/.env"
CONTAINER=saturn
IMAGE=saturn:latest
REBUILD_SCRIPT="saturn/scripts/docker-rebuild.sh"

# --- Secret: single source of truth is saturn/.env (also the container's
# --- --env-file). The host viz-server needs the SAME SATURN_SESSION__SECRET or
# --- its collab session cookies won't verify against the backend.
if [[ ! -f "$ENV_FILE" ]]; then
  echo "ERROR: $ENV_FILE not found. Create it (SATURN_SESSION__SECRET, SATURN_CREDENTIALS__KEY, API keys)." >&2
  exit 1
fi
SATURN_SESSION__SECRET="$(grep -E '^SATURN_SESSION__SECRET=' "$ENV_FILE" | head -1 | cut -d= -f2-)"
if [[ -z "${SATURN_SESSION__SECRET}" ]]; then
  echo "ERROR: SATURN_SESSION__SECRET is not set in $ENV_FILE." >&2
  exit 1
fi
export SATURN_SESSION__SECRET

# --- Backend: ensure the Saturn container is up. Reuse by default; rebuild only
# --- on --rebuild or when the image/container doesn't exist yet.
container_exists() { docker ps -a --format '{{.Names}}' | grep -qx "$CONTAINER"; }
container_running() { docker ps --format '{{.Names}}' | grep -qx "$CONTAINER"; }
image_exists() { docker image inspect "$IMAGE" >/dev/null 2>&1; }

if [[ "$REBUILD" == 1 ]] || ! image_exists || ! container_exists; then
  echo "==> Building + starting Saturn backend (docker-rebuild.sh)"
  "$REBUILD_SCRIPT"
elif ! container_running; then
  echo "==> Starting existing Saturn container"
  docker start "$CONTAINER" >/dev/null
else
  echo "==> Reusing running Saturn container (use --rebuild to rebuild)"
fi

# --- Wait for the backend to accept connections before starting the frontend,
# --- so the client doesn't bounce to login against a not-yet-listening API.
echo "Waiting for Saturn on :3000..."
for _ in $(seq 1 60); do
  if curl -s -o /dev/null http://localhost:3000/ 2>/dev/null; then
    break
  fi
  sleep 1
done

cleanup() {
  echo ""
  echo "Shutting down host processes (Saturn container left running — 'docker stop saturn' to stop it)..."
  kill "$VIZ_PID" "$DX_PID" "$CADDY_PID" 2>/dev/null || true
  wait "$VIZ_PID" "$DX_PID" "$CADDY_PID" 2>/dev/null || true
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
echo "  Saturn:     http://localhost:3000  (docker container '$CONTAINER')"
echo "  Visualizer: http://localhost:9000  (via Caddy proxy)"
echo "  Direct:     http://localhost:8080  (dx serve, no proxy)"
echo "  viz-server: http://localhost:3100"
echo ""
echo "  For remote access:  ngrok http 9000"
echo ""
echo "Press Ctrl+C to stop the host processes (Saturn container keeps running)."

wait

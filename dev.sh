#!/usr/bin/env bash
# Full dev stack: Saturn backend (docker) + viz-server + dx serve + Caddy.
# Usage: ./dev.sh [--rebuild] [--release]
#   --rebuild  fresh backend image/container (dev-fast profile — quick build)
#   --release  optimized backend binary (slow build, faster runtime)
# Secrets from saturn/.env; container stays running after Ctrl-C (`docker stop saturn`).

set -euo pipefail

REBUILD=0
PROFILE_ARG=""
for arg in "$@"; do
  case "$arg" in
    --rebuild) REBUILD=1 ;;
    --release) PROFILE_ARG=--release ;;
    *) echo "usage: $0 [--rebuild] [--release]" >&2; exit 2 ;;
  esac
done

ENV_FILE="saturn/.env"
CONTAINER=saturn
IMAGE=saturn:latest
REBUILD_SCRIPT="saturn/scripts/docker-rebuild.sh"

# Secret source of truth: saturn/.env — host needs same value or cookies fail.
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

container_exists() { docker ps -a --format '{{.Names}}' | grep -qx "$CONTAINER"; }
container_running() { docker ps --format '{{.Names}}' | grep -qx "$CONTAINER"; }
image_exists() { docker image inspect "$IMAGE" >/dev/null 2>&1; }

if [[ "$REBUILD" == 1 ]] || ! image_exists || ! container_exists; then
  echo "==> Building + starting Saturn backend (docker-rebuild.sh)"
  # Unquoted on purpose: empty expands to no argument at all.
  "$REBUILD_SCRIPT" $PROFILE_ARG
elif ! container_running; then
  [[ -n "$PROFILE_ARG" ]] && echo "note: $PROFILE_ARG ignored without --rebuild"
  echo "==> Starting existing Saturn container"
  docker start "$CONTAINER" >/dev/null
else
  [[ -n "$PROFILE_ARG" ]] && echo "note: $PROFILE_ARG ignored without --rebuild"
  echo "==> Reusing running Saturn container (use --rebuild to rebuild)"
fi

# Wait for backend readiness first, or the client bounces to login against a dead API.
echo "Waiting for Saturn on :3000..."
for _ in $(seq 1 60); do
  if curl -s -o /dev/null http://localhost:3000/ 2>/dev/null; then
    break
  fi
  sleep 1
done

# Collected as they start: Ctrl-C between two launches must still reap the
# ones already running, and `set -u` would abort on a not-yet-assigned PID.
PIDS=()
cleanup() {
  trap - EXIT INT TERM   # signal exit fires the handler twice otherwise
  echo ""
  echo "Shutting down host processes (Saturn container left running — 'docker stop saturn' to stop it)..."
  if [[ ${#PIDS[@]} -gt 0 ]]; then
    kill "${PIDS[@]}" 2>/dev/null || true
    wait "${PIDS[@]}" 2>/dev/null || true
  fi
}
trap cleanup EXIT INT TERM

echo "Starting viz-server on :3100..."
cargo run -p saturn-app-server &
PIDS+=("$!")

echo "Starting dx serve on :8080..."
(cd crates/saturn-app-client && dx serve --platform web) &
PIDS+=("$!")

echo "Starting Caddy reverse proxy on :9000..."
caddy run --config Caddyfile --adapter caddyfile 2>&1 | sed 's/^/[caddy] /' &
PIDS+=("$!")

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

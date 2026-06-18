#!/usr/bin/env bash
#
# Rebuild the Saturn binary, image, and container in one shot.
#
# Usage: scripts/docker-rebuild.sh [--logs]
#   --logs   tail container logs after starting (Ctrl-C to detach)
#
# Requires: docker, a `.env` file in the project root with API keys.

set -euo pipefail

# Runtime root = parent of this script's directory (the saturn/ dir). The
# image is built from the REPO root one level up (so docker/entrypoint.sh is in
# context); the binary build and .env stay rooted here.
cd "$(dirname "$0")/.."
REPO_ROOT="$(cd .. && pwd)"

IMAGE=saturn:latest
CONTAINER=saturn
DATA_VOLUME=saturn-data
UPLOADS_VOLUME=saturn-uploads
WORKSPACE_VOLUME=saturn-workspace
CARGO_CACHE_VOLUME=cargo-cache
PORT=3000

if [[ ! -f .env ]]; then
  echo "error: .env file not found in $(pwd)" >&2
  echo "       create one with ANTHROPIC_API_KEY=..., etc." >&2
  exit 1
fi

echo "==> Building release binary (rust:1-bookworm)"
docker run --rm \
  -v "$PWD":/src -w /src \
  -v "$CARGO_CACHE_VOLUME":/usr/local/cargo/registry \
  rust:1-bookworm \
  cargo build --release

echo "==> Building image $IMAGE (context = repo root, -f saturn/Dockerfile)"
docker build -f "$PWD/Dockerfile" -t "$IMAGE" "$REPO_ROOT"

if docker ps -a --format '{{.Names}}' | grep -q "^${CONTAINER}$"; then
  echo "==> Removing existing container $CONTAINER"
  docker rm -f "$CONTAINER" >/dev/null
fi

echo "==> Starting container $CONTAINER"
# No --restart needed: the image runs docker/entrypoint.sh with ROLE=runtime,
# whose supervisor relaunches saturn in-place on the canvas-import exit (75).
# A genuine crash exits the container so the failure is visible (not looped).
docker run -d \
  -p "${PORT}:3000" \
  -v "${DATA_VOLUME}:/app/data" \
  -v "${UPLOADS_VOLUME}:/app/uploads" \
  -v "${WORKSPACE_VOLUME}:/workspace" \
  --env-file .env \
  --name "$CONTAINER" \
  "$IMAGE" >/dev/null

echo "==> Running:"
docker ps --filter "name=^${CONTAINER}$" --format 'table {{.Names}}\t{{.Status}}\t{{.Ports}}'

if [[ "${1:-}" == "--logs" ]]; then
  echo "==> Tailing logs (Ctrl-C to detach)"
  docker logs -f "$CONTAINER"
fi

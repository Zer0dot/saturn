#!/usr/bin/env bash
#
# Rebuild the Saturn binary, image, and container in one shot.
#
# Usage: scripts/docker-rebuild.sh [--release] [--logs]
#   --release  optimized build (default: dev-fast — much quicker to compile)
#   --logs     tail container logs after starting (Ctrl-C to detach)
#
# Requires: docker, a `.env` file in the project root with API keys.

set -euo pipefail

# Runtime root = parent of this script's dir. Image builds from the repo root
# one level up (docker/entrypoint.sh needs that context); binary + .env stay here.
cd "$(dirname "$0")/.."
REPO_ROOT="$(cd .. && pwd)"

IMAGE=saturn:latest
CONTAINER=saturn
DATA_VOLUME=saturn-data
UPLOADS_VOLUME=saturn-uploads
WORKSPACE_VOLUME=saturn-workspace
CARGO_CACHE_VOLUME=cargo-cache
PORT=3000
PROFILE=dev-fast
LOGS=0

for arg in "$@"; do
  case "$arg" in
    --release) PROFILE=release ;;
    --logs) LOGS=1 ;;
    *) echo "usage: $0 [--release] [--logs]" >&2; exit 2 ;;
  esac
done

# Dedicated target dir: the container's rustc differs from the host's, so a
# shared one would rebuild the world on every host/docker alternation (and
# leave root-owned artifacts behind).
DOCKER_TARGET=target/docker
# Profile-independent staging path: the Dockerfile COPY (and the .dockerignore
# exception re-including it) never has to know which profile was built.
STAGED_BIN=target/docker-bin/saturn

if [[ ! -f .env ]]; then
  echo "error: .env file not found in $(pwd)" >&2
  echo "       create one with ANTHROPIC_API_KEY=..., etc." >&2
  exit 1
fi

echo "==> Building $PROFILE binary (rust:1-bookworm)"
# Staging happens in-container: cargo runs as root there, so the host user
# can't write into the dirs it creates. The trap hands them back on failure
# too — otherwise a broken build leaves root-owned trees behind.
docker run --rm \
  -v "$PWD":/src -w /src \
  -v "$CARGO_CACHE_VOLUME":/usr/local/cargo/registry \
  -e CARGO_TARGET_DIR="/src/$DOCKER_TARGET" \
  -e PROFILE="$PROFILE" \
  -e TARGET_DIR="$DOCKER_TARGET" \
  -e STAGED_BIN="$STAGED_BIN" \
  -e STAGED_DIR="$(dirname "$STAGED_BIN")" \
  -e HOST_OWNER="$(id -u):$(id -g)" \
  rust:1-bookworm \
  sh -euc '
    # `|| true`: a chown failure must not replace the build exit status.
    # A hard kill skips this; the next run hands ownership back on its way out.
    hand_back() {
      chown "$HOST_OWNER" target Cargo.lock 2>/dev/null || true
      chown -R "$HOST_OWNER" "$TARGET_DIR" "$STAGED_DIR" 2>/dev/null || true
    }
    trap hand_back EXIT
    cargo build --profile "$PROFILE"
    install -D -m 0755 "$TARGET_DIR/$PROFILE/saturn" "$STAGED_BIN"
  '

echo "==> Building image $IMAGE (context = repo root, -f saturn/Dockerfile)"
docker build -f "$PWD/Dockerfile" -t "$IMAGE" "$REPO_ROOT"

if docker ps -a --format '{{.Names}}' | grep -q "^${CONTAINER}$"; then
  echo "==> Removing existing container $CONTAINER"
  docker rm -f "$CONTAINER" >/dev/null
fi

# OpenAI's Codex client registration pins the redirect to localhost:1455, so
# the host port must reach the guest listener. Publishing a busy port would
# fail the whole run, so drop the feature instead — same call the selfhost
# launcher makes. Set CODEX_OAUTH=0 to opt out.
CODEX_ARGS=()
if [[ "${CODEX_OAUTH:-1}" == "1" ]]; then
  if (exec 3<>/dev/tcp/127.0.0.1/1455) 2>/dev/null; then
    exec 3<&- 3>&-
    echo "==> port 1455 is in use (a running \`codex login\`?) — ChatGPT sign-in off"
  else
    CODEX_ARGS=(-p "127.0.0.1:1455:1455" -e SATURN_SELFHOST__CODEX_OAUTH=true)
  fi
fi

echo "==> Starting container $CONTAINER"
# No --restart: entrypoint.sh's ROLE=runtime supervisor relaunches saturn
# in-place on the canvas-import exit (75); a genuine crash exits visibly.
docker run -d \
  -p "${PORT}:3000" \
  "${CODEX_ARGS[@]}" \
  -v "${DATA_VOLUME}:/app/data" \
  -v "${UPLOADS_VOLUME}:/app/uploads" \
  -v "${WORKSPACE_VOLUME}:/workspace" \
  --env-file .env \
  --name "$CONTAINER" \
  "$IMAGE" >/dev/null

echo "==> Running:"
docker ps --filter "name=^${CONTAINER}$" --format 'table {{.Names}}\t{{.Status}}\t{{.Ports}}'

if [[ "$LOGS" == 1 ]]; then
  echo "==> Tailing logs (Ctrl-C to detach)"
  docker logs -f "$CONTAINER"
fi

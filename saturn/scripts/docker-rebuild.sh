#!/usr/bin/env bash
#
# Build the Saturn binary and the runtime image (saturn/Dockerfile).
#
# Usage: scripts/docker-rebuild.sh [--release]
#   --release  optimized build (default: dev-fast — much quicker to compile)
#
# It starts nothing: the runtime refuses to boot in a plain container. Run
# local changes with ../dev.sh.

set -euo pipefail

# Runtime root = parent of this script's dir. Image builds from the repo root
# one level up (docker/entrypoint.sh needs that context); the binary stays here.
cd "$(dirname "$0")/.."
REPO_ROOT="$(cd .. && pwd)"

IMAGE=saturn:latest
CARGO_CACHE_VOLUME=cargo-cache
PROFILE=dev-fast

for arg in "$@"; do
  case "$arg" in
    --release) PROFILE=release ;;
    *) echo "usage: $0 [--release]" >&2; exit 2 ;;
  esac
done

# Dedicated target dir: the container's rustc differs from the host's, so a
# shared one would rebuild the world on every host/docker alternation (and
# leave root-owned artifacts behind).
DOCKER_TARGET=target/docker
# Profile-independent staging path: the Dockerfile COPY (and the .dockerignore
# exception re-including it) never has to know which profile was built.
STAGED_BIN=target/docker-bin/saturn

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

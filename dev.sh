#!/usr/bin/env bash
# Development runs the complete stack in the managed guest.
set -euo pipefail
LAUNCHER="${SATURN_VM_LAUNCHER:-saturn-selfhost}"
if ! command -v "$LAUNCHER" >/dev/null 2>&1; then
  echo "Install the packaged VM launcher or set SATURN_VM_LAUNCHER; direct host execution is unsupported." >&2
  exit 1
fi
REBUILD=0
ARGS=()
for arg in "$@"; do
  case "$arg" in
    --rebuild) REBUILD=1 ;;
    --release) ;;
    *) ARGS+=("$arg") ;;
  esac
done
if [[ "$REBUILD" == 1 ]]; then
  if [[ -z "${SATURN_IMAGE:-}" ]]; then
    echo "Set SATURN_IMAGE to your published candidate tenant image before --rebuild." >&2
    exit 2
  fi
  "$LAUNCHER" down
  "$LAUNCHER" update
fi
exec "$LAUNCHER" up "${ARGS[@]}"

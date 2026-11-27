#!/usr/bin/env bash
# Exact-image boot proof on a disposable KVM/HVF-capable host.
set -euo pipefail
if [[ "$#" != 2 || ! "$2" =~ @sha256:[0-9a-f]{64}$ ]]; then
  echo "usage: $0 /path/to/saturn-selfhost registry/image@sha256:digest" >&2
  exit 2
fi
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
LAUNCHER="$1"
IMAGE="$2"
# A test must not inherit operator host-folder mounts or an unrelated AppDir.
unset SATURN_MOUNTS APPDIR
export SATURN_BIND=127.0.0.1 SATURN_MODE=vm
# Host-only registry authentication remains available after HOME is isolated.
# The launcher never sends DOCKER_CONFIG or its contents into the guest.
export DOCKER_CONFIG="${DOCKER_CONFIG:-$HOME/.docker}"
DOCKER_CONFIG="$(cd "$(dirname "$DOCKER_CONFIG")" && pwd)/$(basename "$DOCKER_CONFIG")"
export DOCKER_CONFIG
EVIDENCE="${SATURN_ISOLATION_EVIDENCE_DIR:-}"
if [[ -n "$EVIDENCE" ]]; then
  mkdir -p "$EVIDENCE"
  EVIDENCE="$(cd "$EVIDENCE" && pwd)"
  chmod 0700 "$EVIDENCE"
fi
# A short private TMPDIR also isolates the macOS runtime/socket fallback,
# where BaseDirs has no XDG runtime directory. Never address a live VM pidfile.
ROOT="$(mktemp -d /tmp/saturn-isolation.XXXXXX)"
export TMPDIR="$ROOT/tmp"
export HOME="$ROOT/home"
export XDG_CONFIG_HOME="$ROOT/config"
export XDG_CACHE_HOME="$ROOT/cache"
export XDG_RUNTIME_DIR="$ROOT/run"
export SATURN_HOME="$ROOT/data"
export SATURN_IMAGE="$IMAGE"
export SATURN_NO_OPEN=1
export SATURN_VERIFY_ISOLATION=1
# Exercise the existing trusted public URL through HOST launcher -> sealed
# carrier -> actual core guest. The host smoke stays on loopback and models
# the HTTP hop after TLS termination; it never resolves isolation.invalid.
export SATURN_API__EXTERNAL_BASE_URL=https://isolation.invalid
mkdir -p "$HOME" "$XDG_CONFIG_HOME" "$XDG_CACHE_HOME" "$XDG_RUNTIME_DIR" "$TMPDIR"
chmod 0700 "$ROOT" "$HOME" "$XDG_CONFIG_HOME" "$XDG_CACHE_HOME" "$XDG_RUNTIME_DIR" "$TMPDIR"
cleanup() {
  status=$?
  trap - EXIT
  # Capture partial guest diagnostics on a failed boot as well as success. No
  # boot carrier, registry config, HOME, or persistent guest data is an artifact.
  if [[ ! -f "$ROOT/guest.log" ]]; then
    "$LAUNCHER" logs --lines 10000 > "$ROOT/guest.log" 2>&1 || true
  fi
  if [[ -n "$EVIDENCE" ]]; then
    cp "$ROOT/guest.log" "$EVIDENCE/guest.log" || status=1
    "$LAUNCHER" --launcher-version > "$EVIDENCE/launcher-version.txt" 2>&1 || status=1
    printf '%s\n' "$IMAGE" > "$EVIDENCE/image-ref.txt"
    if [[ -f "$ROOT/stack.log" ]]; then cp "$ROOT/stack.log" "$EVIDENCE/stack.log" || status=1; fi
  fi
  "$LAUNCHER" down || status=1
  exit "$status"
}
trap cleanup EXIT
trap 'exit 143' TERM
trap 'exit 130' INT
"$LAUNCHER" up --no-open --no-codex-oauth --port 19000
"$LAUNCHER" logs --lines 10000 > "$ROOT/guest.log"
grep -qx SATURN_ISOLATION_PROBE=PASS "$ROOT/guest.log"
if ! python3 "$SCRIPT_DIR/verify-stack.py" --disposable-root "$ROOT" --verify-public-origin > "$ROOT/stack.log" 2>&1; then
  cat "$ROOT/stack.log"
  exit 1
fi
cat "$ROOT/stack.log"
"$LAUNCHER" --version
printf 'Isolation proof log: %s\n' "$ROOT/guest.log"

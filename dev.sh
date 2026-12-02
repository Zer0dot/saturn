#!/usr/bin/env bash
# Development runs the stack natively from a locally built bundle by default;
# --vm (implied by --rebuild) boots the managed guest through the launcher.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")" && pwd)"
VM=0
REBUILD=0
PROFILE=debug
PROFILE_FLAG=()
ARGS=()
for arg in "$@"; do
  case "$arg" in
    --vm) VM=1 ;;
    --rebuild) REBUILD=1 VM=1 ;;
    --release) PROFILE=release PROFILE_FLAG=(--release) ;;
    *) ARGS+=("$arg") ;;
  esac
done

if [[ "$VM" == 1 ]]; then
  LAUNCHER="${SATURN_VM_LAUNCHER:-saturn-selfhost}"
  if ! command -v "$LAUNCHER" >/dev/null 2>&1; then
    echo "Install the packaged VM launcher or set SATURN_VM_LAUNCHER; --vm has no host fallback." >&2
    exit 1
  fi
  export SATURN_MODE=vm
  if [[ "$REBUILD" == 1 ]]; then
    if [[ -z "${SATURN_IMAGE:-}" ]]; then
      echo "Set SATURN_IMAGE to your published candidate tenant image before --rebuild." >&2
      exit 2
    fi
    "$LAUNCHER" down
    "$LAUNCHER" update
  fi
  exec "$LAUNCHER" up "${ARGS[@]}"
fi

BUNDLE="${SATURN_NATIVE_BUNDLE:-}"
if [[ -z "$BUNDLE" ]]; then
  if ! command -v dx >/dev/null 2>&1; then
    echo "dx is required to build the web client: cargo install --locked --version 0.7.9 dioxus-cli" >&2
    exit 1
  fi
  CADDY="$(command -v caddy || true)"
  if [[ -z "$CADDY" ]]; then
    echo "caddy is required on PATH: https://caddyserver.com/docs/install (or your package manager)" >&2
    exit 1
  fi
  TARGET="${CARGO_TARGET_DIR:-$ROOT/target}"
  RT_TARGET="${CARGO_TARGET_DIR:-$ROOT/saturn/target}"
  (cd "$ROOT/saturn" && cargo build "${PROFILE_FLAG[@]}" --bin saturn --no-default-features)
  (cd "$ROOT" && cargo build "${PROFILE_FLAG[@]}" -p saturn-app-server --no-default-features)
  rm -rf "$TARGET/dx/saturn-app-client/$PROFILE/web/public"
  (cd "$ROOT/crates/saturn-app-client" &&
    dx build "${PROFILE_FLAG[@]}" --platform web --no-default-features --features web,ui-production)
  BUNDLE="$TARGET/native-bundle"
  rm -rf "$BUNDLE"
  mkdir -p "$BUNDLE/bin" "$BUNDLE/web"
  cp "$RT_TARGET/$PROFILE/saturn" "$BUNDLE/bin/saturn"
  cp "$TARGET/$PROFILE/saturn-app-server" "$BUNDLE/bin/saturn-app-server"
  ln -s "$CADDY" "$BUNDLE/bin/caddy"
  cp -R "$TARGET/dx/saturn-app-client/$PROFILE/web/public/." "$BUNDLE/web/"
  cp "$ROOT/saturn/saturn.native.toml" "$BUNDLE/saturn.native.toml"
fi
export SATURN_NATIVE_BUNDLE="$BUNDLE" SATURN_MODE=native

LAUNCHER="${SATURN_LAUNCHER:-}"
if [[ -z "$LAUNCHER" ]] && command -v saturn-selfhost >/dev/null 2>&1; then
  # Captured first: grep -q closing the pipe early would SIGPIPE under pipefail.
  HELP="$(saturn-selfhost --help 2>/dev/null || true)"
  if [[ "$HELP" == *--native* ]]; then
    LAUNCHER=saturn-selfhost
  fi
fi
if [[ -n "$LAUNCHER" ]]; then
  exec "$LAUNCHER" up "${ARGS[@]}"
fi
cd "$ROOT"
exec cargo run --quiet "${PROFILE_FLAG[@]}" -p saturn-selfhost -- up "${ARGS[@]}"

#!/usr/bin/env bash
# Development runs the stack natively from a locally built bundle by default;
# --vm (implied by --rebuild) boots the managed guest through the launcher.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")" && pwd)"
DESKTOP=1
VM=0
REBUILD=0
PROFILE=debug
PROFILE_FLAG=()
ARGS=()
for arg in "$@"; do
  case "$arg" in
    --browser|--no-open) DESKTOP=0 ARGS+=("$arg") ;;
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
  exec "$LAUNCHER" up ${ARGS[@]+"${ARGS[@]}"}
fi

TARGET="${CARGO_TARGET_DIR:-$ROOT/target}"
if [[ ${TARGET:0:1} != / ]]; then
  TARGET="$PWD/$TARGET"
  export CARGO_TARGET_DIR="$TARGET"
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
  RT_TARGET="${CARGO_TARGET_DIR:-$ROOT/saturn/target}"
  (cd "$ROOT/saturn" && cargo build ${PROFILE_FLAG[@]+"${PROFILE_FLAG[@]}"} --bin saturn --no-default-features)
  (cd "$ROOT" && cargo build ${PROFILE_FLAG[@]+"${PROFILE_FLAG[@]}"} -p saturn-app-server --no-default-features)
  rm -rf "$TARGET/dx/saturn-app-client/$PROFILE/web/public"
  (cd "$ROOT/crates/saturn-app-client"
    if [[ "$PROFILE" == debug ]]; then
      # Keep panic names and debug assertions, not hundreds of MB of DWARF.
      export CARGO_PROFILE_WASM_DEV_DEBUG=0
      export CARGO_PROFILE_WASM_DEV_OPT_LEVEL="${CARGO_PROFILE_WASM_DEV_OPT_LEVEL:-1}"
      PROFILE_FLAG=(--debug-symbols false --keep-names)
    fi
    revision="$(git rev-parse HEAD 2>/dev/null || echo unknown)"
    export SATURN_WASM_REVISION="${revision:0:12}"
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

# Custom launchers own desktop integration. Otherwise use this checkout,
# not an older saturn-selfhost on PATH.
if [[ -n ${SATURN_LAUNCHER:-} ]]; then
  exec "$SATURN_LAUNCHER" up ${ARGS[@]+"${ARGS[@]}"}
fi
cd "$ROOT"
cargo build ${PROFILE_FLAG[@]+"${PROFILE_FLAG[@]}"} -p saturn-selfhost
LAUNCHER="$TARGET/$PROFILE/saturn-selfhost"
DIST="$TARGET/$PROFILE/dev-desktop"

build_window() {
  case $(uname -s) in
    Darwin) bash selfhost/package/mac-window/build.sh "$DIST" ;;
    Linux)
      local helper="$DIST/libexec/saturn-window"
      mkdir -p "$DIST/libexec" || return 1
      if [[ -f /etc/NIXOS ]] || ! pkg-config --exists webkit2gtk-4.1 2>/dev/null; then
        command -v nix >/dev/null || return 1
        nix --extra-experimental-features 'nix-command flakes' build ./selfhost#saturn-window \
          --out-link "$DIST/webkit" || return 1
        ln -sf ../webkit/bin/saturn-window "$helper"
      else
        cc -std=gnu11 -pthread -O2 -Wall selfhost/package/linux-window.c selfhost/package/health.c selfhost/package/health_store.c \
          $(pkg-config --cflags --libs webkit2gtk-4.1) \
          -o "$helper.new" && mv -f "$helper.new" "$helper"
      fi ;;
    *) return 1 ;;
  esac
}

if [[ $(uname -s) == Linux ]] && { [[ -z ${DISPLAY:-}${WAYLAND_DISPLAY:-} ]] || grep -qi microsoft /proc/sys/kernel/osrelease; }; then
  DESKTOP=0
fi
if [[ $DESKTOP == 1 && -z ${SATURN_NO_OPEN+x} ]]; then
  if build_window; then
    # current_exe() must resolve inside bin/ next to libexec/. The macOS
    # app also uses bin/saturn to reopen from the Dock.
    mkdir -p "$DIST/bin"
    cp "$LAUNCHER" "$DIST/bin/saturn.new"
    mv -f "$DIST/bin/saturn.new" "$DIST/bin/saturn"
    LAUNCHER="$DIST/bin/saturn"
  else
    echo 'Cannot build desktop client (Linux: WebKitGTK 4.1 development files or Nix; macOS: Xcode). Using browser.' >&2
    ARGS+=(--browser)
  fi
fi
exec "$LAUNCHER" up ${ARGS[@]+"${ARGS[@]}"}

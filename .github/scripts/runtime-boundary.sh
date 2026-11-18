#!/usr/bin/env bash
set -euo pipefail
flags=()
if [ "$AUTH" = open ]; then
  flags+=(--no-default-features)
elif [ "$AUTH" != hosted ]; then
  echo 'Expected hosted or open auth' >&2
  exit 1
fi
bash .github/scripts/prepare-isolation-runner.sh
status=0
if [ "$AUTH" = hosted ]; then
  bash docker/tests/workspace-bootstrap-smoke.sh || status=1
  (
    cd saturn || exit 1
    trap 'sudo chown -R "$(id -u):$(id -g)" target' EXIT
    sudo env \
      HOME="$HOME" \
      PATH="$PATH" \
      RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}" \
      CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" \
      CARGO_PROFILE_DEV_DEBUG="$CARGO_PROFILE_DEV_DEBUG" \
      CARGO_PROFILE_TEST_DEBUG="$CARGO_PROFILE_TEST_DEBUG" \
      SATURN_REQUIRE_USERNS_TEST=1 \
      cargo test --test target_shell -- --nocapture
  ) || status=1
fi
sudo modprobe tun
sudo mkdir -p /dev/net
if ! test -c /dev/net/tun; then sudo mknod /dev/net/tun c 10 200; fi
sudo chmod 0666 /dev/net/tun

BINARY=$(cargo test --manifest-path saturn/Cargo.toml "${flags[@]}" --test managed_domain --no-run --message-format=json | jq -r 'select(.reason == "compiler-artifact" and .target.name == "managed_domain") | .executable // empty')
test -n "$BINARY"
RUNTIME=$(cargo build --manifest-path saturn/Cargo.toml "${flags[@]}" --bin saturn --message-format=json | jq -r 'select(.reason == "compiler-artifact" and .target.name == "saturn" and .target.kind == ["bin"]) | .executable // empty')
test -n "$RUNTIME"
export SATURN_RUNTIME_BINARY="$RUNTIME"
# The root-run test above may have unpacked crates the runner cannot read.
sudo chown -R "$(id -u):$(id -g)" "${CARGO_HOME:-$HOME/.cargo}/registry"
SUPERVISOR=$(cargo build -p saturn-supervisor --message-format=json-render-diagnostics | jq -r 'select(.reason == "compiler-artifact" and .target.name == "saturn-supervisor" and .target.kind == ["bin"]) | .executable // empty')
test -n "$SUPERVISOR"
export SATURN_SUPERVISOR_BINARY="$SUPERVISOR"
# The canvas isolation probe runs the real viz server, built for this job's auth.
APP_SERVER=$(cargo build -p saturn-app-server "${flags[@]}" --message-format=json-render-diagnostics | jq -r 'select(.reason == "compiler-artifact" and .target.name == "saturn-app-server" and .target.kind == ["bin"]) | .executable // empty')
test -n "$APP_SERVER"
export SATURN_APP_SERVER_BINARY="$APP_SERVER"
if [ "$AUTH" = hosted ]; then
  UNIT=$(cargo test --manifest-path saturn/Cargo.toml --lib --no-run --message-format=json | jq -r 'select(.reason == "compiler-artifact" and .target.kind == ["lib"] and .profile.test) | .executable // empty')
  test -n "$UNIT"
  SATURN_DOMAIN_TEST_BINARY="$BINARY" SATURN_DOMAIN_UNIT_BINARY="$UNIT" python3 docker/tests/packaging-smoke.py
else
  SATURN_DOMAIN_TEST_BINARY="$BINARY" python3 docker/tests/packaging-smoke.py
fi

exit "$status"

#!/usr/bin/env bash
# Saturn-tenant container entrypoint. Dispatches on $ROLE.
#
#   ROLE=edge   → run only saturn-app-edge (single proc, public Fly app)
#   ROLE=tenant → run saturn + saturn-app-server + Caddy under a supervisor
#
# Tenant-role supervisor: launch all three, propagate signals, exit non-zero
# if any one dies. Fly restarts the Machine on non-zero exit.

set -euo pipefail

ROLE="${ROLE:-tenant}"

case "$ROLE" in
  edge)
    echo "[entrypoint] role=edge — starting saturn-app-edge"
    exec /usr/local/bin/saturn-app-edge
    ;;

  tenant)
    echo "[entrypoint] role=tenant — seeding volume layout"

    # Idempotent — runs every boot, no-ops if already populated.
    # The DBs (/data/saturn.db, /data/viz.db) are NOT pre-created; their
    # owning processes create them on first write with root:root 0600.
    mkdir -p /data/uploads /data/workspace
    chown agent:agent /data/uploads /data/workspace
    chmod 0755         /data/uploads /data/workspace

    # Seed the agent user's gitconfig on first boot. Lives at
    # /data/workspace/.gitconfig (= agent's $HOME). Mirrors what the Saturn
    # runtime Dockerfile writes at build time; we can't do it at build time
    # because /data is a Fly volume mount, empty until first boot.
    if [ ! -f /data/workspace/.gitconfig ]; then
      echo "[entrypoint] seeding /data/workspace/.gitconfig"
      sudo -u agent git config --global credential.https://github.com.helper '!gh auth git-credential'
      sudo -u agent git config --global credential.https://gist.github.com.helper '!gh auth git-credential'
      sudo -u agent git config --global init.defaultBranch main
    fi

    echo "[entrypoint] starting saturn-runtime (:3000)"
    # cd /app so Saturn's Config::load() finds /app/saturn.toml.
    # Env-var SATURN_* overrides (DATABASE__PATH, UPLOADS__DIR, etc.) layer
    # on top per figment's precedence rules.
    cd /app
    /usr/local/bin/saturn &
    SATURN_PID=$!

    echo "[entrypoint] starting saturn-app-server (:3100)"
    VIZ_SERVER_BIND=127.0.0.1:3100 /usr/local/bin/saturn-app-server &
    VIZ_PID=$!

    echo "[entrypoint] starting Caddy (:8080)"
    /usr/local/bin/caddy run --config /app/Caddyfile --adapter caddyfile &
    CADDY_PID=$!

    shutdown() {
      echo "[entrypoint] received signal — shutting down"
      kill -TERM "${SATURN_PID}" "${VIZ_PID}" "${CADDY_PID}" 2>/dev/null || true
      wait 2>/dev/null || true
      exit 0
    }
    trap shutdown INT TERM

    # `wait -n` exits when ANY child exits. If one dies unexpectedly we tear
    # the other two down and exit non-zero so Fly restarts the Machine.
    if wait -n; then
      EXIT_CODE=0
    else
      EXIT_CODE=$?
    fi
    echo "[entrypoint] a process exited (status ${EXIT_CODE}); shutting others down"
    kill -TERM "${SATURN_PID}" "${VIZ_PID}" "${CADDY_PID}" 2>/dev/null || true
    wait 2>/dev/null || true
    exit "${EXIT_CODE}"
    ;;

  *)
    echo "ERROR: unknown ROLE=${ROLE} (expected: edge|tenant)" >&2
    exit 2
    ;;
esac

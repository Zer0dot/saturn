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
    #
    # /data/state is root-only (0700): Saturn's saturn.db + viz.db live here
    # (via SATURN_DATABASE__PATH / VIZ_DB_PATH) so the unprivileged `agent`
    # user that bash-tool commands drop to cannot read them. uploads +
    # workspace are agent-owned so agents can use them.
    mkdir -p /data/state
    chown root:root /data/state
    chmod 0700      /data/state
    # Reconcile each DB's on-disk location with where the app is *configured*
    # to look (SATURN_DATABASE__PATH / VIZ_DB_PATH). Gated on the config: only
    # act when it points into /data/state, otherwise we'd orphan data the
    # running app still reads from /data. Per-DB and WAL-atomic — a DB's
    # -wal/-shm only ever travel *with* their own DB, never onto a foreign one.
    #
    #   target exists  → it's the live DB; delete any stray /data/<db>* the app
    #                    created when the env was briefly wrong (a fresh empty
    #                    DB + its WAL). Never moves that WAL onto the real DB.
    #   target missing → first relocation: move the DB plus its own -wal/-shm.
    reconcile_db() {
      base="$1"
      if [ -f "/data/state/$base" ]; then
        rm -f "/data/$base" "/data/$base-wal" "/data/$base-shm"
      elif [ -f "/data/$base" ]; then
        for ext in "" "-wal" "-shm"; do
          [ -f "/data/$base$ext" ] && mv "/data/$base$ext" "/data/state/$base$ext"
        done
      fi
    }
    case "${SATURN_DATABASE__PATH:-}" in /data/state/*) reconcile_db saturn.db ;; esac
    case "${VIZ_DB_PATH:-}"           in /data/state/*) reconcile_db viz.db ;; esac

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

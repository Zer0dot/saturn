#!/usr/bin/env bash
# Container entrypoint; dispatches on $ROLE: edge (saturn-app-edge only),
# tenant (saturn+viz-server+Caddy under a supervisor), runtime (saturn only, dev).
# Supervisor relaunches in-place on import-restart exit 75; other exits propagate.

set -euo pipefail

ROLE="${ROLE:-tenant}"

# Saturn's post-import restart request; keep in sync with
# IMPORT_RESTART_EXIT_CODE in saturn/src/api/backup.rs.
IMPORT_RESTART_CODE=75

# Reap PID-1 orphans (spawned MCP servers) so restarts don't duplicate them.
reap_orphans() { pkill -TERM -P 1 2>/dev/null || true; }

case "$ROLE" in
  edge)
    echo "[entrypoint] role=edge — starting saturn-app-edge"
    exec /usr/local/bin/saturn-app-edge
    ;;

  tenant)
    echo "[entrypoint] role=tenant — seeding volume layout"

    # /data/state stays root-only (0700) so the unprivileged `agent` user
    # (bash-tool cmds) can't read the DBs; uploads/workspace are agent-owned.
    mkdir -p /data/state
    chown root:root /data/state
    chmod 0700      /data/state
    # Gated on config targeting /data/state, else we'd orphan data still
    # read from /data. WAL-atomic: -wal/-shm move only with their own DB;
    # strays from a briefly-wrong env are deleted, never merged.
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

    # /data is a Fly volume, empty until boot — can't seed at build time.
    if [ ! -f /data/workspace/.gitconfig ]; then
      echo "[entrypoint] seeding /data/workspace/.gitconfig"
      sudo -u agent git config --global credential.https://github.com.helper '!gh auth git-credential'
      sudo -u agent git config --global credential.https://gist.github.com.helper '!gh auth git-credential'
      sudo -u agent git config --global init.defaultBranch main
    fi

    start_stack() {
      echo "[entrypoint] starting saturn-runtime (:3000)"
      # cd /app so Config::load() finds /app/saturn.toml (SATURN_* env layers on).
      cd /app
      /usr/local/bin/saturn &
      SATURN_PID=$!

      echo "[entrypoint] starting saturn-app-server (:3100)"
      VIZ_SERVER_BIND=127.0.0.1:3100 /usr/local/bin/saturn-app-server &
      VIZ_PID=$!

      echo "[entrypoint] starting Caddy (:8080)"
      /usr/local/bin/caddy run --config /app/Caddyfile --adapter caddyfile &
      CADDY_PID=$!
    }

    stop_stack() {
      kill -TERM "${SATURN_PID}" "${VIZ_PID}" "${CADDY_PID}" 2>/dev/null || true
      wait "${SATURN_PID}" "${VIZ_PID}" "${CADDY_PID}" 2>/dev/null || true
      reap_orphans
    }

    shutdown() {
      echo "[entrypoint] received signal — shutting down"
      stop_stack
      exit 0
    }
    trap shutdown INT TERM

    # Import-restart exits relaunch in-place (bare `docker run` has no restart
    # policy); any other exit propagates so Fly restarts the Machine.
    while true; do
      start_stack
      if wait -n; then
        EXIT_CODE=0
      else
        EXIT_CODE=$?
      fi
      echo "[entrypoint] a process exited (status ${EXIT_CODE}); stopping stack"
      stop_stack
      if [ "${EXIT_CODE}" = "${IMPORT_RESTART_CODE}" ]; then
        echo "[entrypoint] canvas-import restart — relaunching stack"
        sleep 1
        continue
      fi
      exit "${EXIT_CODE}"
    done
    ;;

  runtime)
    # Dev image: saturn only (host runs viz-server+Caddy); state at /app/data.
    cd /app

    shutdown() {
      echo "[entrypoint] received signal — shutting down"
      kill -TERM "${SATURN_PID:-}" 2>/dev/null || true
      wait 2>/dev/null || true
      reap_orphans
      exit 0
    }
    trap shutdown INT TERM

    while true; do
      echo "[entrypoint] starting saturn-runtime (:3000)"
      /usr/local/bin/saturn &
      SATURN_PID=$!
      if wait "${SATURN_PID}"; then
        EXIT_CODE=0
      else
        EXIT_CODE=$?
      fi
      reap_orphans
      if [ "${EXIT_CODE}" = "${IMPORT_RESTART_CODE}" ]; then
        echo "[entrypoint] canvas-import restart — relaunching saturn"
        sleep 1
        continue
      fi
      echo "[entrypoint] saturn exited (status ${EXIT_CODE})"
      exit "${EXIT_CODE}"
    done
    ;;

  *)
    echo "ERROR: unknown ROLE=${ROLE} (expected: edge|tenant|runtime)" >&2
    exit 2
    ;;
esac

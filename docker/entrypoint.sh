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
# The namespace supervisor is spared: killing it on an import-restart would
# drop every agent back to the unprivileged runuser path.
reap_orphans() {
  for p in $(pgrep -P 1 2>/dev/null); do
    [ "$p" = "${ANCHOR_PID:-}" ] && continue
    kill -TERM "$p" 2>/dev/null || true
  done
}

case "$ROLE" in
  edge)
    echo "[entrypoint] role=edge — starting saturn-app-edge"
    exec /usr/local/bin/saturn-app-edge
    ;;

  tenant)
    echo "[entrypoint] role=tenant — seeding volume layout"

    # /data/state stays root-only (0700) so the unprivileged `agent` user
    # (bash-tool cmds) can't read the DBs; workspace leaves are agent-owned.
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

    # Never chown through a preexisting symlink or operator mount on the volume.
    for dir in /data/workspace /data/workspace/shared /data/workspace/agents; do
      if [ -L "$dir" ] || mountpoint -q "$dir"; then
        echo "[entrypoint] unsafe workspace container: $dir" >&2
        exit 1
      fi
    done
    mkdir -p /data/uploads /data/workspace /data/workspace/shared /data/workspace/agents
    chown agent:agent /data/uploads /data/workspace/shared
    chown root:agent /data/workspace
    chown root:root /data/workspace/agents
    # The sticky root-owned HOME keeps existing dotdirs writable while the
    # agent cannot rename the root-owned agents container.
    chmod 1775 /data/workspace
    chmod 0755 /data/uploads /data/workspace/shared /data/workspace/agents
    # Created here, not by the runtime: the namespace anchor binds it and starts
    # before the runtime would have made it.
    mkdir -p /data/skills

    # /data is a Fly volume, empty until boot — can't seed at build time.
    if [ -L /data/workspace/.gitconfig ] && [ ! -f /data/workspace/.gitconfig ]; then
      echo "[entrypoint] HOME gitconfig link has no file target; preserving without seeding" >&2
    elif [ ! -f /data/workspace/.gitconfig ]; then
      echo "[entrypoint] seeding /data/workspace/.gitconfig"
      runuser -u agent -- git config --global credential.https://github.com.helper '!gh auth git-credential'
      runuser -u agent -- git config --global credential.https://gist.github.com.helper '!gh auth git-credential'
      runuser -u agent -- git config --global init.defaultBranch main
    fi

    # Agents join this namespace to install packages as root. Backgrounded: the
    # first-boot base copy takes ~a minute, and the runtime re-reads the anchor
    # per command, so it starts on the runuser path and switches once ready.
    # On by default: with no sudoers grant, this is the only route to root for
    # package installs. Set SATURN_AGENT_NS=0 to run without it.
    if [ "${SATURN_AGENT_NS:-1}" = "1" ]; then
      echo "[entrypoint] starting agent namespace anchor"
      # Restarts a crashed anchor a few times; a clean exit means it declined
      # (no userns, no disk) and retrying would just repeat that verdict.
      anchor_supervisor() {
        tries=0
        while [ "$tries" -lt 3 ]; do
          /usr/local/bin/agent-ns.py && return 0
          tries=$((tries + 1))
          echo "[entrypoint] agent namespace anchor died; restart ${tries}/3"
          sleep 5
        done
        echo "[entrypoint] agent namespace unavailable; agents stay unprivileged"
      }
      anchor_supervisor &
      ANCHOR_PID=$!
      # Disowned so the supervisor's `wait -n` never sees it: an anchor exit
      # must degrade agents to the runuser path, not tear the container down.
      disown "$ANCHOR_PID" 2>/dev/null || true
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
    # A reused named volume may retain the old agent-owned /workspace layout.
    for dir in /workspace /workspace/shared /workspace/agents; do
      if [ -L "$dir" ]; then
        echo "[entrypoint] unsafe workspace container: $dir" >&2
        exit 1
      fi
    done
    for dir in /workspace/shared /workspace/agents; do
      if mountpoint -q "$dir"; then
        echo "[entrypoint] unsafe workspace mount: $dir" >&2
        exit 1
      fi
    done
    mkdir -p /workspace/shared /workspace/agents
    chown root:agent /workspace
    chown root:root /workspace/agents
    chown agent:agent /workspace/shared
    chmod 1775 /workspace
    chmod 0755 /workspace/shared /workspace/agents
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

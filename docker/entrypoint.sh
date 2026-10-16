#!/usr/bin/env bash
set -euo pipefail
ROLE="${ROLE:-tenant}"
IMPORT_RESTART_CODE=75
case "$ROLE" in
  edge) exec /usr/local/bin/saturn-app-edge ;;
  tenant|runtime) ;;
  *) echo "unknown ROLE=$ROLE" >&2; exit 2 ;;
esac
if [[ "${SATURN_AGENT_NS:-1}" != 1 ]]; then
  echo "agent isolation is mandatory" >&2
  exit 1
fi
# /data/state stays root-only (0700) so the unprivileged `agent` user
# (bash-tool cmds) can't read the DBs; workspace leaves are agent-owned.
# SQLite probes /var/tmp before /tmp; the read-only virtiofs export can pass
# access(2) yet fail open(2). Use private disk spill storage, not /tmp tmpfs.
# Probe before either SQLite application starts, never set process env late.
/usr/bin/python3 /usr/local/bin/sqlite-temp.py
export SQLITE_TMPDIR=/data/state/sqlite-tmp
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

mkdir -p /data/state/core-home
chmod 0700 /data/state/core-home
export HOME=/data/state/core-home
export SATURN_DATABASE__PATH=/data/state/saturn.db
export VIZ_DB_PATH=/data/state/viz.db
export SATURN_UPLOADS__DIR=/data/uploads
export SATURN_SKILLS__DIR=/data/skills
export SATURN_WORKSPACE__ROOT=/data/workspace
export SATURN_TOOLS__BASH__WORKING_DIR=/data/workspace
export SATURN_TOOLS__BASH__NAMESPACE_PID_FILE=/run/saturn-agent-ns.pid
export SATURN_TOOLS__BASH__NAMESPACE_ROOT=/data/agentroot/merged

anchor_supervisor() {
  CHILD_PID=""
  trap '[[ -z "$CHILD_PID" ]] || kill -TERM "$CHILD_PID" 2>/dev/null; wait "$CHILD_PID" 2>/dev/null; exit 0' TERM INT
  for tries in 1 2 3; do
    /usr/local/bin/agent-ns.py &
    CHILD_PID=$!
    wait "$CHILD_PID" || true
    echo "[entrypoint] isolated worker exited; attempt $tries/3" >&2
    sleep 1
  done
  return 1
}
anchor_supervisor &
ANCHOR_PID=$!
SATURN_PID=""
VIZ_PID=""
CADDY_PID=""
shutdown() {
  trap - INT TERM
  for pid in "$SATURN_PID" "$VIZ_PID" "$CADDY_PID" "$ANCHOR_PID"; do
    [[ -z "$pid" ]] || kill -TERM "$pid" 2>/dev/null || true
  done
  wait 2>/dev/null || true
}
trap 'shutdown; exit 0' INT TERM

# Readiness includes all namespaces, mounts and egress, never only process liveness.
READY=0
for ((i=0; i<2000; i++)); do
  if python3 - <<'CHECK' 2>/dev/null
import json, os, stat
path = "/run/saturn-agent-ns.pid"
st = os.lstat(path)
assert stat.S_ISREG(st.st_mode) and st.st_uid == 0 and stat.S_IMODE(st.st_mode) == 0o600
with open(path) as f:
    r = json.load(f)
assert r["version"] == 1 and r["root"] == "/data/agentroot/merged"
pid = r["pid"]
with open(f"/proc/{pid}/stat") as f:
    assert int(f.read().rsplit(")", 1)[1].split()[19]) == r["start_time"]
for kind in ("user", "mnt", "pid", "net"):
    assert os.readlink(f"/proc/{pid}/ns/{kind}") != os.readlink(f"/proc/self/ns/{kind}")
CHECK
  then
    READY=1
    break
  fi
  if ! kill -0 "$ANCHOR_PID" 2>/dev/null; then break; fi
  sleep 1
done
if [[ "$READY" != 1 ]]; then
  echo "[entrypoint] isolation unavailable; refusing stack startup" >&2
  shutdown
  exit 1
fi
if [[ "${SATURN_VERIFY_ISOLATION:-0}" == 1 ]]; then
  /usr/bin/python3 /usr/local/bin/isolation-probe.py
fi
cd /app
if [[ "$ROLE" == tenant ]]; then
  VIZ_SERVER_BIND=127.0.0.1:3100 /usr/local/bin/saturn-app-server &
  VIZ_PID=$!
  /usr/local/bin/caddy run --config /app/Caddyfile --adapter caddyfile &
  CADDY_PID=$!
fi
while true; do
  /usr/local/bin/saturn &
  SATURN_PID=$!
  CORE_PIDS=("$SATURN_PID")
  [[ -z "$VIZ_PID" ]] || CORE_PIDS+=("$VIZ_PID" "$CADDY_PID")
  EXITED_PID=""
  if wait -n -p EXITED_PID "${CORE_PIDS[@]}"; then STATUS=0; else STATUS=$?; fi
  if [[ "$EXITED_PID" == "$SATURN_PID" && "$STATUS" == "$IMPORT_RESTART_CODE" ]]; then
    echo "[entrypoint] canvas-import restart — relaunching Saturn only"
    continue
  fi
  shutdown
  exit "$STATUS"
done

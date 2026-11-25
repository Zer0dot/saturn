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
# R is this canvas runtime's data root (default /data). The anchor script owns
# its validation and the per-root manifest name; a bad root never boots.
if ! LAYOUT="$(env -u SATURN_TOOLS__BASH__NAMESPACE_PID_FILE /usr/bin/python3 /usr/local/bin/agent-ns.py --layout)"; then
  echo "[entrypoint] unusable data root" >&2
  exit 1
fi
{ read -r R; read -r NS_PID_FILE; read -r SKILLS_DIR; } <<<"$LAYOUT"
# /data/state stays root-only (0700) so the unprivileged `agent` user
# (bash-tool cmds) can't read the DBs; workspace leaves are agent-owned.
# SQLite probes /var/tmp before /tmp; the read-only virtiofs export can pass
# access(2) yet fail open(2). Use private disk spill storage, not /tmp tmpfs.
# Probe before either SQLite application starts, never set process env late.
/usr/bin/python3 /usr/local/bin/sqlite-temp.py "$R"
export SQLITE_TMPDIR="$R/state/sqlite-tmp"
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
# Only the default root ever held the legacy flat layout.
if [ "$R" = /data ]; then
  case "${SATURN_DATABASE__PATH:-}" in /data/state/*) reconcile_db saturn.db ;; esac
  case "${VIZ_DB_PATH:-}"           in /data/state/*) reconcile_db viz.db ;; esac
fi

# Never chown through a preexisting symlink or operator mount on the volume.
for dir in "$R/workspace" "$R/workspace/shared" "$R/workspace/agents"; do
  if [ -L "$dir" ] || mountpoint -q "$dir"; then
    echo "[entrypoint] unsafe workspace container: $dir" >&2
    exit 1
  fi
done
mkdir -p "$R/uploads" "$R/workspace" "$R/workspace/shared" "$R/workspace/agents"
chown agent:agent "$R/uploads" "$R/workspace/shared"
chown root:agent "$R/workspace"
chown root:root "$R/workspace/agents"
# The sticky root-owned HOME keeps existing dotdirs writable while the
# agent cannot rename the root-owned agents container.
chmod 1775 "$R/workspace"
chmod 0755 "$R/uploads" "$R/workspace/shared" "$R/workspace/agents"
# Created here, not by the runtime: the namespace anchor binds it and starts
# before the runtime would have made it.
mkdir -p "$SKILLS_DIR"

# /data is a Fly volume, empty until boot — can't seed at build time.
# The agent's HOME is this root's workspace, whatever its passwd entry says.
agent_git() { runuser -u agent -- env HOME="$R/workspace" git config --global "$@"; }
if [ -L "$R/workspace/.gitconfig" ] && [ ! -f "$R/workspace/.gitconfig" ]; then
  echo "[entrypoint] HOME gitconfig link has no file target; preserving without seeding" >&2
elif [ ! -f "$R/workspace/.gitconfig" ]; then
  echo "[entrypoint] seeding $R/workspace/.gitconfig"
  agent_git credential.https://github.com.helper '!gh auth git-credential'
  agent_git credential.https://gist.github.com.helper '!gh auth git-credential'
  agent_git init.defaultBranch main
fi

mkdir -p "$R/state/core-home"
chmod 0700 "$R/state/core-home"
export HOME="$R/state/core-home"
export SATURN_DATABASE__PATH="$R/state/saturn.db"
export VIZ_DB_PATH="$R/state/viz.db"
export SATURN_UPLOADS__DIR="$R/uploads"
if [ "$R" = /data ]; then
  export SATURN_SKILLS__DIR=/data/skills
else
  # A validated shared skills catalog may be supplied; the agent HOME cannot follow passwd.
  export SATURN_SKILLS__DIR="$SKILLS_DIR"
  export SATURN_TOOLS__BASH__HOME="$R/workspace"
fi
export SATURN_WORKSPACE__ROOT="$R/workspace"
export SATURN_TOOLS__BASH__WORKING_DIR="$R/workspace"
export SATURN_TOOLS__BASH__NAMESPACE_PID_FILE="$NS_PID_FILE"
export SATURN_TOOLS__BASH__NAMESPACE_ROOT="$R/agentroot/merged"

# agent-ns.py exits with this after its domain reached ready (e.g. a heal).
ANCHOR_RESTART_CODE=75
anchor_supervisor() {
  CHILD_PID=""
  trap '[[ -z "$CHILD_PID" ]] || kill -TERM "$CHILD_PID" 2>/dev/null; wait "$CHILD_PID" 2>/dev/null; exit 0' TERM INT
  local tries=0 status
  while (( tries < 3 )); do
    status=0
    /usr/local/bin/agent-ns.py &
    CHILD_PID=$!
    wait "$CHILD_PID" || status=$?
    if [[ "$status" == "$ANCHOR_RESTART_CODE" ]]; then
      tries=0
      echo "[entrypoint] isolated worker restarting after readiness" >&2
    else
      tries=$((tries + 1))
      echo "[entrypoint] isolated worker exited; attempt $tries/3" >&2
    fi
    sleep 1
  done
  return 1
}
anchor_supervisor &
ANCHOR_PID=$!
SATURN_PID=""
VIZ_PID=""
CADDY_PID=""
SUPERVISOR_PID=""
shutdown() {
  trap - INT TERM
  for pid in "$SUPERVISOR_PID" "$SATURN_PID" "$VIZ_PID" "$CADDY_PID" "$ANCHOR_PID"; do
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
path = os.environ["SATURN_TOOLS__BASH__NAMESPACE_PID_FILE"]
st = os.lstat(path)
assert stat.S_ISREG(st.st_mode) and st.st_uid == 0 and stat.S_IMODE(st.st_mode) == 0o600
with open(path) as f:
    r = json.load(f)
assert r["version"] == 1 and r["root"] == os.environ["SATURN_TOOLS__BASH__NAMESPACE_ROOT"]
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
  # The other canvases of this container: one supervisor, owned by the default
  # root's stack. It starts nothing until the registry lists a canvas. An
  # image from before the supervisor still serves its default canvas.
  if [[ "$R" != /data ]]; then
    :
  elif [[ -x /usr/local/bin/saturn-supervisor ]]; then
    /usr/local/bin/saturn-supervisor --managed &
    SUPERVISOR_PID=$!
  else
    echo "[entrypoint] no saturn-supervisor in this image; only the default canvas is served" >&2
  fi
fi
while true; do
  /usr/local/bin/saturn &
  SATURN_PID=$!
  CORE_PIDS=("$SATURN_PID")
  [[ -z "$VIZ_PID" ]] || CORE_PIDS+=("$VIZ_PID" "$CADDY_PID")
  [[ -z "$SUPERVISOR_PID" ]] || CORE_PIDS+=("$SUPERVISOR_PID")
  EXITED_PID=""
  if wait -n -p EXITED_PID "${CORE_PIDS[@]}"; then STATUS=0; else STATUS=$?; fi
  if [[ "$EXITED_PID" == "$SATURN_PID" && "$STATUS" == "$IMPORT_RESTART_CODE" ]]; then
    if [[ "$ROLE" != runtime || "${SATURN_SUPERVISED_CANVAS:-0}" != 1 ]]; then
      echo "[entrypoint] canvas-import restart — relaunching Saturn only"
      continue
    fi
    # Let the supervisor restart both processes so viz consumes its staged DB.
  fi
  shutdown
  exit "$STATUS"
done

#!/usr/bin/env bash
# Exercise the actual entrypoint with stub services and isolated Docker volumes.
set -euo pipefail

repo_root="$(cd "$(dirname "$0")/../.." && pwd)"
mkdir -p "$repo_root/saturn/target"
tenant_fresh="$(mktemp -d "$repo_root/saturn/target/tenant-fresh.XXXXXX")"
tenant_reused="$(mktemp -d "$repo_root/saturn/target/tenant-reused.XXXXXX")"
dev_reused="$(mktemp -d "$repo_root/saturn/target/dev-reused.XXXXXX")"
dangling_fixture="$(mktemp -d "$repo_root/saturn/target/tenant-dangling.XXXXXX")"
unsafe_fixture="$(mktemp -d "$repo_root/saturn/target/tenant-unsafe.XXXXXX")"
dockerfile="$(mktemp "$repo_root/saturn/target/bootstrap-dockerfile.XXXXXX")"
tenant_image="saturn-bootstrap-tenant-$$"
dev_image="saturn-bootstrap-dev-$$"
tenant_container="saturn-bootstrap-tenant-$$"
dev_container="saturn-bootstrap-dev-$$"
dev_fresh_container="saturn-bootstrap-dev-fresh-$$"
dangling_container="saturn-bootstrap-dangling-$$"
unsafe_container="saturn-bootstrap-unsafe-$$"
dev_fresh_volume="saturn-bootstrap-dev-fresh-$$"
cleanup() {
  docker rm -f "$tenant_container" "$dev_container" "$dev_fresh_container" \
    "$dangling_container" "$unsafe_container" >/dev/null 2>&1 || true
  docker volume rm "$dev_fresh_volume" >/dev/null 2>&1 || true
  docker image rm "$tenant_image" "$dev_image" >/dev/null 2>&1 || true
  sudo rm -rf -- "$tenant_fresh" "$tenant_reused" "$dev_reused" \
    "$dangling_fixture" "$unsafe_fixture"
  rm -f -- "$dockerfile"
}
trap cleanup EXIT

cat > "$dockerfile" <<'DOCKERFILE'
FROM ubuntu:24.04 AS base
RUN apt-get update && apt-get install -y --no-install-recommends git passwd util-linux procps \
    && rm -rf /var/lib/apt/lists/*
RUN mkdir -p /app \
    && printf '#!/bin/sh\nsleep 600\n' > /usr/local/bin/saturn \
    && chmod +x /usr/local/bin/saturn \
    && ln -s saturn /usr/local/bin/saturn-app-server \
    && ln -s saturn /usr/local/bin/caddy
COPY docker/entrypoint.sh /usr/local/bin/entrypoint.sh
ENTRYPOINT ["/bin/bash", "/usr/local/bin/entrypoint.sh"]
FROM base AS tenant
RUN useradd --home-dir /data/workspace --shell /bin/bash agent
FROM base AS dev
RUN useradd --create-home --home-dir /workspace --shell /bin/bash agent \
    && mkdir -p /workspace/shared /workspace/agents \
    && chown root:agent /workspace \
    && chown root:root /workspace/agents \
    && chown agent:agent /workspace/shared \
    && chmod 1775 /workspace \
    && chmod 0755 /workspace/shared /workspace/agents
RUN runuser -u agent -- git config --global credential.https://github.com.helper '!gh auth git-credential' \
    && runuser -u agent -- git config --global init.defaultBranch main
DOCKERFILE

docker build -q --target tenant -t "$tenant_image" -f - "$repo_root" < "$dockerfile"
docker build -q --target dev -t "$dev_image" -f - "$repo_root" < "$dockerfile"

wait_for_boot() {
  local target="$1" ready=0
  for _ in $(seq 1 100); do
    if docker logs "$target" 2>&1 | grep -q 'starting saturn-runtime' \
      && docker exec "$target" test -d /app 2>/dev/null; then
      ready=1
      break
    fi
    sleep 0.1
  done
  if [ "$ready" -ne 1 ]; then
    docker logs "$target" >&2
    exit 1
  fi
}

check_layout() {
  local target="$1" home="$2" expected_branch="$3"
  docker exec "$target" sh -ec '
    home="$1"; branch="$2"; uid="$(id -u agent)"; gid="$(id -g agent)"
    test "$(stat -c %u:%g:%a "$home")" = "0:$gid:1775"
    test "$(stat -c %u:%a "$home/agents")" = "0:755"
    test "$(stat -c %u:%a "$home/shared")" = "$uid:755"
    runuser -u agent -- sh -ec '\''
      home="$1"; branch="$2"
      test "$HOME" = "$home"
      test "$(git config --global init.defaultBranch)" = "$branch"
      touch "$HOME/new-home-writable"
      touch "$HOME/shared/shared-writable"
      ! mv "$HOME/agents" "$HOME/agents-renamed"
      ! rmdir "$HOME/agents"
    '\'' sh "$home" "$branch"
    test -f "$home/new-home-writable"
    test -f "$home/shared/shared-writable"
    test -d "$home/agents"
  ' sh "$home" "$expected_branch"
}

seed_legacy() {
  local image="$1" volume="$2" home="$3" root_mount="$4" branch="$5"
  docker run --rm --entrypoint sh -v "$volume:$root_mount" "$image" -ec '
    home="$1"; branch="$2"
    mkdir -p "$home/shared" "$home/agents/retained" "$home/.local/bin" "$home/.cargo/bin" "$home/.config/legacy"
    chown -R agent:agent "$home"
    printf "#!/bin/sh\necho legacy-local\n" > "$home/.local/bin/legacy-local"
    printf "#!/bin/sh\necho legacy-cargo\n" > "$home/.cargo/bin/legacy-cargo"
    chmod +x "$home/.local/bin/legacy-local" "$home/.cargo/bin/legacy-cargo"
    echo legacy-setting > "$home/.config/legacy/settings"
    echo keep > "$home/agents/retained/private"
    chown -R agent:agent "$home"
    runuser -u agent -- git config --file "$home/.config/legacy/gitconfig" init.defaultBranch "$branch"
    runuser -u agent -- git config --file "$home/shared/.gitconfig-real" init.defaultBranch shared-preserved
    runuser -u agent -- ln -s .config/legacy/gitconfig "$home/.gitconfig"
    runuser -u agent -- ln -s .gitconfig-real "$home/shared/.gitconfig"
  ' sh "$home" "$branch" >/dev/null
}

check_legacy() {
  local target="$1" home="$2" branch="$3"
  check_layout "$target" "$home" "$branch"
  docker exec "$target" sh -ec '
    home="$1"
    test "$(cat "$home/agents/retained/private")" = keep
    test "$(readlink "$home/.gitconfig")" = .config/legacy/gitconfig
    test "$(readlink "$home/shared/.gitconfig")" = .gitconfig-real
    test "$(git config --file "$home/shared/.gitconfig" init.defaultBranch)" = shared-preserved
    runuser -u agent -- sh -ec '\''
      home="$1"
      export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"
      test "$(legacy-local)" = legacy-local
      test "$(legacy-cargo)" = legacy-cargo
      test "$(cat "$HOME/.config/legacy/settings")" = legacy-setting
      touch "$HOME/agents/retained/private-writable"
    '\'' sh "$home"
    test -f "$home/agents/retained/private-writable"
  ' sh "$home"
}

# Fresh tenant volume: HOME, git helper, root-owned sticky parent, private leaf.
docker run -d --name "$tenant_container" -e ROLE=tenant -e SATURN_AGENT_NS=0 \
  -v "$tenant_fresh:/data" "$tenant_image" >/dev/null
wait_for_boot "$tenant_container"
check_layout "$tenant_container" /data/workspace main
docker exec "$tenant_container" sh -ec '
  test "$(stat -c %u:%a /data/state)" = "0:700"
  runuser -u agent -- sh -ec '\''
    test "$(git config --global credential.https://github.com.helper)" = "!gh auth git-credential"
  '\''
'
docker rm -f "$tenant_container" >/dev/null

# Reused tenant volume: preserve every old-HOME dotdir and a private leaf.
seed_legacy "$tenant_image" "$tenant_reused" /data/workspace /data legacy-tenant
docker run -d --name "$tenant_container" -e ROLE=tenant -e SATURN_AGENT_NS=0 \
  -v "$tenant_reused:/data" "$tenant_image" >/dev/null
wait_for_boot "$tenant_container"
check_legacy "$tenant_container" /data/workspace legacy-tenant
docker rm -f "$tenant_container" >/dev/null
docker run -d --name "$tenant_container" -e ROLE=tenant -e SATURN_AGENT_NS=0 \
  -v "$tenant_reused:/data" "$tenant_image" >/dev/null
wait_for_boot "$tenant_container"
check_legacy "$tenant_container" /data/workspace legacy-tenant

# Reused dev volume also retains the linked git worktree's metadata.
seed_legacy "$dev_image" "$dev_reused" /workspace /workspace legacy-dev
docker run --rm --entrypoint sh -v "$dev_reused:/workspace" "$dev_image" -ec '
  runuser -u agent -- sh -ec '\''
    git init -q "$HOME/shared/repo"
    git -C "$HOME/shared/repo" -c user.name=Test -c user.email=test@example.test \
      commit -qm seed --allow-empty
    git -C "$HOME/shared/repo" worktree add -q -b child "$HOME/agents/retained/repo"
  '\''
' >/dev/null
docker run -d --name "$dev_container" -e ROLE=runtime \
  -v "$dev_reused:/workspace" "$dev_image" >/dev/null
wait_for_boot "$dev_container"
check_legacy "$dev_container" /workspace legacy-dev
docker exec "$dev_container" runuser -u agent -- git -C /workspace/agents/retained/repo \
  rev-parse --is-inside-work-tree | grep -qx true
docker rm -f "$dev_container" >/dev/null
docker run -d --name "$dev_container" -e ROLE=runtime \
  -v "$dev_reused:/workspace" "$dev_image" >/dev/null
wait_for_boot "$dev_container"
check_legacy "$dev_container" /workspace legacy-dev
docker exec "$dev_container" runuser -u agent -- git -C /workspace/agents/retained/repo \
  rev-parse --is-inside-work-tree | grep -qx true

# Fresh dev named volume is seeded from the dev image (including gitconfig).
docker volume create "$dev_fresh_volume" >/dev/null
docker run -d --name "$dev_fresh_container" -e ROLE=runtime \
  -v "$dev_fresh_volume:/workspace" "$dev_image" >/dev/null
wait_for_boot "$dev_fresh_container"
check_layout "$dev_fresh_container" /workspace main

# A dangling HOME config link must remain untouched; no root seeding through it.
docker run --rm --entrypoint sh -v "$dangling_fixture:/data" "$tenant_image" -ec '
  mkdir -p /data/workspace
  chown agent:agent /data/workspace
  runuser -u agent -- ln -s .config/missing /data/workspace/.gitconfig
' >/dev/null
docker run -d --name "$dangling_container" -e ROLE=tenant -e SATURN_AGENT_NS=0 \
  -v "$dangling_fixture:/data" "$tenant_image" >/dev/null
wait_for_boot "$dangling_container"
docker logs "$dangling_container" 2>&1 | grep 'gitconfig link has no file target' >/dev/null
docker exec "$dangling_container" sh -ec '
  test -L /data/workspace/.gitconfig
  test ! -e /data/workspace/.config/missing
  runuser -u agent -- sh -ec '\''
    test "$HOME" = /data/workspace
    touch "$HOME/dangling-home-writable"
  '\''
  test -f /data/workspace/dangling-home-writable
'

# Symlinked agents container must fail before any chown or mutation of target.
docker run --rm --entrypoint sh -v "$unsafe_fixture:/data" "$tenant_image" -ec '
  mkdir -p /data/workspace /data/untouched
  echo keep > /data/untouched/sentinel
  ln -s /data/untouched /data/workspace/agents
' >/dev/null
set +e
unsafe_output="$(timeout 20s docker run --rm --name "$unsafe_container" \
  -e ROLE=tenant -e SATURN_AGENT_NS=0 -v "$unsafe_fixture:/data" "$tenant_image" 2>&1)"
unsafe_code=$?
set -e
if [ "$unsafe_code" -ne 1 ] || ! grep -q 'unsafe workspace container' <<< "$unsafe_output"; then
  echo "$unsafe_output" >&2
  echo 'symlinked agents parent did not fail closed' >&2
  exit 1
fi
test "$(sudo cat "$unsafe_fixture/untouched/sentinel")" = keep

echo 'tenant/dev fresh+reused HOME, tools, config, worktrees and parent smoke passed'

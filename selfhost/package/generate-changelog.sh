#!/usr/bin/env bash
# Generate the "What's new" section for a self-host release: commits since the
# last selfhost-v* tag, split into Saturn (app) and Self-host CLI sections by
# the paths each commit touches. Needs git-cliff on PATH (CI pins the version
# via versions.env). Usage: generate-changelog.sh <version>  (markdown → stdout)

set -euo pipefail
trap 'echo "ERROR: generate-changelog.sh failed at line ${LINENO} (exit $?)" >&2' ERR

VERSION="${1:?usage: generate-changelog.sh <version (X.Y.Z, no leading v)>}"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(git -C "${SCRIPT_DIR}" rev-parse --show-toplevel)"
CONFIG="${SCRIPT_DIR}/cliff.toml"

command -v git-cliff >/dev/null || {
  echo "git-cliff not found on PATH (cargo install git-cliff, or grab a release binary)" >&2
  exit 1
}

# Paths whose commits are user-visible app changes (ship via `saturn update`).
SATURN_PATHS=(
  "saturn/**"
  "crates/saturn-app-client/**"
  "crates/saturn-app-server/**"
  "crates/saturn-app-auth/**"
)
# Paths whose commits change the launcher binary / bundle itself.
CLI_PATHS=(
  "crates/saturn-selfhost/**"
  "selfhost/**"
)

section() {
  local title="$1"
  shift
  local include=()
  local p
  for p in "$@"; do
    include+=(--include-path "$p")
  done
  local body
  body="$(git-cliff --repository "${REPO_ROOT}" --config "${CONFIG}" \
    --unreleased --tag "selfhost-v${VERSION}" "${include[@]}")"
  # A section with no matching commits is omitted entirely.
  if [ -n "$(echo "${body}" | tr -d '[:space:]')" ]; then
    printf '### %s\n\n%s\n\n' "${title}" "${body}"
  fi
}

section "Saturn" "${SATURN_PATHS[@]}"
section "Self-host CLI" "${CLI_PATHS[@]}"

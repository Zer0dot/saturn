#!/usr/bin/env bash
# The disposable CI runner must meet the same userns prerequisite as Linux
# selfhost preflight. This does not change worker mount/device/capability gates.
set -euo pipefail
if [[ ${GITHUB_ACTIONS:-} != true || -z ${RUNNER_TEMP:-} ]]; then
  echo 'isolation runner preparation requires disposable GitHub Actions' >&2
  exit 1
fi
printf 'ISOLATION_RUNNER_KERNEL=%s\n' "$(uname -r)"
key=kernel.apparmor_restrict_unprivileged_userns
if value=$(sysctl -n "$key" 2>/dev/null); then
  [[ $value =~ ^[01]$ ]]
  printf 'ISOLATION_RUNNER_USERNS_RESTRICTION_BEFORE=%s\n' "$value"
  sudo sysctl -w "$key=0"
  test "$(sysctl -n "$key")" = 0
  echo 'ISOLATION_RUNNER_USERNS_RESTRICTION_AFTER=0'
else
  echo 'ISOLATION_RUNNER_USERNS_RESTRICTION=absent'
fi

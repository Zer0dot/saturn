#!/usr/bin/env bash
# Local clean-room wrapper for build-appdir.sh: runs it inside the pinned
# UBUNTU_BASE container so the artifact's glibc floor matches CI regardless of
# the host distro. Artifacts land in <repo>/dist, caches in
# selfhost/package/.build (both owned by the invoking user afterwards).
set -euo pipefail
trap 'echo "ERROR: build-in-docker.sh failed at line ${LINENO} (exit $?)" >&2' ERR

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
# shellcheck source=versions.env
source "${SCRIPT_DIR}/versions.env"

if ! command -v docker >/dev/null 2>&1; then
    echo "ERROR: docker is required" >&2
    exit 1
fi

# The container writes dist/ + .build/ as root; hand them back on EXIT so a
# failed build doesn't strand root-owned files the invoking user can't clean up.
reown() {
    docker run --rm -v "${REPO_ROOT}":/src "${UBUNTU_BASE}" \
        chown -R "$(id -u):$(id -g)" /src/dist /src/selfhost/package/.build 2>/dev/null || true
}
trap reown EXIT

# Cargo registry cache in a named volume; target dir inside .build so the
# container never writes root-owned files into the host ./target.
docker run --rm \
    -v "${REPO_ROOT}":/src \
    -v saturn-selfhost-cargo:/root/.cargo/registry \
    -w /src \
    -e OUT_DIR=/src/dist \
    -e BUILD_DIR=/src/selfhost/package/.build \
    -e CARGO_TARGET_DIR=/src/selfhost/package/.build/target \
    -e RUST_TOOLCHAIN="${RUST_TOOLCHAIN}" \
    "${UBUNTU_BASE}" bash -ceu '
        export DEBIAN_FRONTEND=noninteractive
        apt-get update -q
        apt-get install -qy --no-install-recommends \
            build-essential curl ca-certificates git pkg-config libclang-dev \
            libcap-ng-dev patchelf e2fsprogs file desktop-file-utils \
            libwebkit2gtk-4.1-dev bubblewrap xdg-dbus-proxy
        curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal \
            --default-toolchain "${RUST_TOOLCHAIN}"
        . "$HOME/.cargo/env"
        selfhost/package/build-appdir.sh
    '
echo "✓ done — dist/ + .build/ returned to $(id -un)"

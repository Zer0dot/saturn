#!/usr/bin/env bash
# Build the native-mode bundle the launcher runs without the microVM:
#   saturn-native-<version>-<os>-<arch>/{bin/{saturn,saturn-app-server,caddy},
#   web/, saturn.native.toml, licenses/}
# packed as <name>.tar.gz plus a one-line <name>.tar.gz.sha256 for SHA256SUMS.
#
# On Linux run it in the UBUNTU_BASE container from versions.env (glibc floor).
#
# Env:
#   VERSION    release version X.Y.Z    (required; names the asset)
#   WEB_DIR    prebuilt `dx build` public dir (required; arch-independent)
#   OUT_DIR    artifact destination     (default: <repo>/dist-native)
#   BUILD_DIR  scratch                  (default: <repo>/selfhost/package/.build-native)
#   CARGO_TARGET_DIR  honored for both cargo roots if set
set -euo pipefail
trap 'echo "ERROR: build-native-bundle.sh failed at line ${LINENO} (exit $?)" >&2' ERR

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
# shellcheck source=versions.env
source "${SCRIPT_DIR}/versions.env"

: "${VERSION:?set VERSION=X.Y.Z}"
: "${WEB_DIR:?set WEB_DIR to the dx build web/public dir}"
OUT_DIR="${OUT_DIR:-${REPO_ROOT}/dist-native}"
BUILD_DIR="${BUILD_DIR:-${SCRIPT_DIR}/.build-native}"
[ -f "${WEB_DIR}/index.html" ] || { echo "ERROR: ${WEB_DIR}/index.html missing" >&2; exit 1; }

case "$(uname -s)" in
    Linux) os=linux ;;
    Darwin) os=macos ;;
    *) echo "ERROR: unsupported OS $(uname -s)" >&2; exit 1 ;;
esac
case "$(uname -m)" in
    x86_64 | amd64) arch=x86_64 ;;
    aarch64 | arm64) arch=aarch64 ;;
    *) echo "ERROR: unsupported arch $(uname -m)" >&2; exit 1 ;;
esac
case "${os}-${arch}" in
    linux-x86_64) target=x86_64-unknown-linux-gnu caddy_asset=linux_amd64 caddy_sha="${CADDY_LINUX_AMD64_SHA256}" ;;
    macos-aarch64) target=aarch64-apple-darwin caddy_asset=mac_arm64 caddy_sha="${CADDY_MAC_ARM64_SHA256}" ;;
    *) echo "ERROR: no native bundle for ${os}-${arch}" >&2; exit 1 ;;
esac
name="saturn-native-${VERSION}-${os}-${arch}"

sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    else
        shasum -a 256 "$1" | awk '{print $1}'
    fi
}

if [ "${os}" = linux ]; then
    # awk consumes the whole stream — `| head -1` SIGPIPEs ldd under pipefail.
    host_glibc="$(ldd --version | awk 'NR==1 { print $NF }')"
    if [ "$(printf '%s\n2.35\n' "${host_glibc}" | sort -V | tail -1)" != "2.35" ]; then
        echo "WARNING: building against glibc ${host_glibc} > 2.35 — the bundle will not run on ${UBUNTU_BASE}-era distros" >&2
    fi
fi

echo "→ cargo build saturn + saturn-app-server"
rt_target="${CARGO_TARGET_DIR:-${REPO_ROOT}/saturn/target}"
viz_target="${CARGO_TARGET_DIR:-${REPO_ROOT}/target}"
(cd "${REPO_ROOT}/saturn" && cargo build --release --locked --bin saturn)
(cd "${REPO_ROOT}" && cargo build --release --locked -p saturn-app-server)

echo "→ caddy ${CADDY_VERSION} (${caddy_asset})"
mkdir -p "${BUILD_DIR}"
caddy_dir="$(mktemp -d "${BUILD_DIR}/caddy.XXXXXX")"
caddy_tgz="${caddy_dir}/caddy.tar.gz"
curl -fL --retry 3 --retry-all-errors -o "${caddy_tgz}" \
    "https://github.com/caddyserver/caddy/releases/download/v${CADDY_VERSION}/caddy_${CADDY_VERSION}_${caddy_asset}.tar.gz"
got="$(sha256_of "${caddy_tgz}")"
if [ "${got}" != "${caddy_sha}" ]; then
    echo "ERROR: caddy checksum mismatch: expected ${caddy_sha}, got ${got}" >&2
    exit 1
fi
tar -xzf "${caddy_tgz}" -C "${caddy_dir}" caddy LICENSE

echo "→ assemble ${name}"
stage="${BUILD_DIR}/${name}"
rm -rf "${stage}"
mkdir -p "${stage}/bin" "${stage}/web" "${stage}/licenses"
install -m 0755 "${rt_target}/release/saturn" "${stage}/bin/saturn"
install -m 0755 "${viz_target}/release/saturn-app-server" "${stage}/bin/saturn-app-server"
install -m 0755 "${caddy_dir}/caddy" "${stage}/bin/caddy"
install -m 0644 "${caddy_dir}/LICENSE" "${stage}/licenses/caddy-LICENSE"
rm -rf "${caddy_dir}"
install -m 0644 "${REPO_ROOT}/LICENSE" "${stage}/licenses/saturn-LICENSE"
install -m 0644 "${REPO_ROOT}/docs/icon-credits.md" "${stage}/licenses/icon-credits.md"
notices="${stage}/licenses/THIRD-PARTY-NOTICES.txt"
"${SCRIPT_DIR}/third-party-notices.sh" bin/saturn \
    "${REPO_ROOT}/saturn/Cargo.toml" "${target}" >"${notices}"
"${SCRIPT_DIR}/third-party-notices.sh" bin/saturn-app-server \
    "${REPO_ROOT}/crates/saturn-app-server/Cargo.toml" "${target}" >>"${notices}"
"${SCRIPT_DIR}/third-party-notices.sh" "web (WebAssembly client)" \
    "${REPO_ROOT}/crates/saturn-app-client/Cargo.toml" wasm32-unknown-unknown \
    --no-default-features --features "${WEB_FEATURES}" >>"${notices}"
cp "$(rustc --print sysroot)/share/doc/rust/COPYRIGHT-library.html" "${stage}/licenses/rust-std-COPYRIGHT.html"
python3 "${SCRIPT_DIR}/go-notices.py" bin/caddy "${stage}/bin/caddy" \
    >"${stage}/licenses/caddy-THIRD-PARTY-NOTICES.txt"
cp -R "${WEB_DIR}/." "${stage}/web/"
install -m 0644 "${REPO_ROOT}/saturn/saturn.native.toml" "${stage}/saturn.native.toml"

"${SCRIPT_DIR}/check-licenses.sh" "${stage}/licenses" \
    saturn-LICENSE icon-credits.md rust-std-COPYRIGHT.html caddy-LICENSE \
    "caddy-THIRD-PARTY-NOTICES.txt:Go modules in bin/caddy$" \
    "THIRD-PARTY-NOTICES.txt:Rust crates in bin/saturn$" \
    "THIRD-PARTY-NOTICES.txt:Rust crates in bin/saturn-app-server$" \
    "THIRD-PARTY-NOTICES.txt:Rust crates in web (WebAssembly client)$"

# The launcher's unpacker refuses hard links and links that leave the bundle.
links="$(find "${stage}" -type l)"
if [ -n "${links}" ]; then
    echo "ERROR: bundle contains symlinks: ${links}" >&2
    exit 1
fi
caddy_reported="$("${stage}/bin/caddy" version)"
case "${caddy_reported}" in
    "v${CADDY_VERSION} "*) ;;
    *) echo "ERROR: bundled caddy reports ${caddy_reported}" >&2; exit 1 ;;
esac

echo "→ pack"
mkdir -p "${OUT_DIR}"
# COPYFILE_DISABLE: macOS tar would otherwise add AppleDouble ._ entries.
COPYFILE_DISABLE=1 tar -C "${BUILD_DIR}" -czf "${OUT_DIR}/${name}.tar.gz" "${name}"
printf '%s  %s\n' "$(sha256_of "${OUT_DIR}/${name}.tar.gz")" "${name}.tar.gz" \
    >"${OUT_DIR}/${name}.tar.gz.sha256"
cat "${OUT_DIR}/${name}.tar.gz.sha256"
echo "✓ ${OUT_DIR}/${name}.tar.gz"

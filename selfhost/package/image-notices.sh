#!/usr/bin/env bash
# Collect the licenses of what the container image's builder stage ships.
# Usage: image-notices.sh <dir>
# Caddy's and the GitHub CLI's come from their binaries, in the final stage.
set -euo pipefail

out="$1"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
# shellcheck source=versions.env
source "${SCRIPT_DIR}/versions.env"

case "$(uname -m)" in
    x86_64) target=x86_64-unknown-linux-gnu rtk_target=x86_64-unknown-linux-musl ;;
    aarch64) target=aarch64-unknown-linux-gnu rtk_target=aarch64-unknown-linux-gnu ;;
    *) echo "ERROR: no container image for $(uname -m)" >&2; exit 1 ;;
esac

mkdir -p "${out}"
install -m 0644 "${REPO_ROOT}/LICENSE" "${out}/saturn-LICENSE"
install -m 0644 "${REPO_ROOT}/docs/icon-credits.md" "${out}/icon-credits.md"
install -m 0644 "$(rustc --print sysroot)/share/doc/rust/COPYRIGHT-library.html" "${out}/rust-std-COPYRIGHT.html"

# RTK's release archive holds only its binary.
rtk_version="$(sed -n 's/^version=//p' "${REPO_ROOT}/docker/rtk/install.sh")"
rtk="$(mktemp -d)"
trap 'rm -rf "${rtk}"' EXIT
curl -fsSL --retry 3 --retry-all-errors -o "${rtk}/source.tar.gz" \
    "https://github.com/rtk-ai/rtk/archive/refs/tags/v${rtk_version}.tar.gz"
echo "${RTK_SOURCE_SHA256}  ${rtk}/source.tar.gz" | sha256sum -c -
tar -xzf "${rtk}/source.tar.gz" -C "${rtk}" --strip-components=1
install -m 0644 "${rtk}/LICENSE" "${out}/rtk-LICENSE"

notices="${out}/THIRD-PARTY-NOTICES.txt"
"${SCRIPT_DIR}/third-party-notices.sh" saturn \
    "${REPO_ROOT}/saturn/Cargo.toml" "${target}" >"${notices}"
for name in saturn-app-server saturn-supervisor; do
    "${SCRIPT_DIR}/third-party-notices.sh" "${name}" \
        "${REPO_ROOT}/crates/${name}/Cargo.toml" "${target}" >>"${notices}"
done
"${SCRIPT_DIR}/third-party-notices.sh" "web (WebAssembly client)" \
    "${REPO_ROOT}/crates/saturn-app-client/Cargo.toml" wasm32-unknown-unknown \
    --no-default-features --features "${WEB_FEATURES}" >>"${notices}"
"${SCRIPT_DIR}/third-party-notices.sh" rtk "${rtk}/Cargo.toml" "${rtk_target}" >>"${notices}"

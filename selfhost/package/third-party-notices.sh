#!/usr/bin/env bash
# Print the licenses of the Rust crates linked into one shipped binary.
# Usage: third-party-notices.sh <name> <Cargo.toml> <target> [cargo-about args...]
# Fails on a crate whose license about.toml does not accept.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=versions.env
source "${SCRIPT_DIR}/versions.env"
name="$1" manifest="$2" target="$3"
shift 3

case "$(uname -s)-$(uname -m)" in
    Linux-x86_64) host=x86_64-unknown-linux-musl sha="${CARGO_ABOUT_LINUX_X86_64_SHA256}" ;;
    Linux-aarch64) host=aarch64-unknown-linux-musl sha="${CARGO_ABOUT_LINUX_AARCH64_SHA256}" ;;
    Darwin-arm64) host=aarch64-apple-darwin sha="${CARGO_ABOUT_MAC_ARM64_SHA256}" ;;
    *) echo "ERROR: no pinned cargo-about for $(uname -s)-$(uname -m)" >&2; exit 1 ;;
esac
release="cargo-about-${CARGO_ABOUT_VERSION}-${host}"
cache="${SCRIPT_DIR}/.build"
if [ ! -x "${cache}/${release}/cargo-about" ]; then
    mkdir -p "${cache}"
    dir="$(mktemp -d "${cache}/cargo-about.XXXXXX")"
    trap 'rm -rf "${dir}"' EXIT
    curl -fsSL --retry 3 --retry-all-errors -o "${dir}/about.tar.gz" \
        "https://github.com/EmbarkStudios/cargo-about/releases/download/${CARGO_ABOUT_VERSION}/${release}.tar.gz"
    checker=(sha256sum)
    command -v sha256sum >/dev/null || checker=(shasum -a 256)
    echo "${sha}  ${dir}/about.tar.gz" | "${checker[@]}" -c - >&2
    tar -xzf "${dir}/about.tar.gz" -C "${dir}"
    rm -rf "${cache:?}/${release}"
    mv "${dir}/${release}" "${cache}/${release}"
fi

printf '%s\n%s\n\n' "Rust crates in ${name}" "================================================================"
"${cache}/${release}/cargo-about" generate --locked --fail --config "${SCRIPT_DIR}/about.toml" \
    --manifest-path "${manifest}" --target "${target}" "$@" "${SCRIPT_DIR}/about.hbs"

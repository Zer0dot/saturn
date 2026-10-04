#!/usr/bin/env bash
set -euo pipefail
# Release assets verified in rtk-ai/rtk's published v0.51.0 checksums.txt.
version=0.51.0
prefix=${1:-/usr/local}
arch=${2:-$(uname -m)}
case "$arch" in
  x86_64|amd64)
    target=x86_64-unknown-linux-musl
    checksum=5028d3b19a8f0990d30fec9fbb07e32782bc5698e618fb1861aad8a9ccba4eb5 ;;
  aarch64|arm64)
    target=aarch64-unknown-linux-gnu
    checksum=8d6d1aad9e69b42481eda7039507d1f7ee93698f87713cecd873d287c1931632 ;;
  *) echo "Unsupported RTK guest architecture: $arch" >&2; exit 1 ;;
esac
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
curl -fsSL --retry 3 "https://github.com/rtk-ai/rtk/releases/download/v${version}/rtk-${target}.tar.gz" -o "$scratch/rtk.tar.gz"
echo "$checksum  $scratch/rtk.tar.gz" | sha256sum -c -
tar -xzf "$scratch/rtk.tar.gz" -C "$scratch" rtk
install -Dm755 "$scratch/rtk" "$prefix/bin/rtk"
install -Dm755 "$(dirname "$0")/filter.py" "$prefix/libexec/saturn-rtk-filter"
RTK_TELEMETRY_DISABLED=1 RTK_SUPPRESS_HOOK_WARNING=1 "$prefix/bin/rtk" --version | grep -Fx 'rtk 0.51.0'

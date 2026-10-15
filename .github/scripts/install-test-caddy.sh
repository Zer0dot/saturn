#!/usr/bin/env bash
set -euo pipefail
[[ $(uname -m) == x86_64 ]] || { echo 'test Caddy installer requires x86_64' >&2; exit 1; }
TMP=$(mktemp -d)
trap 'rm -f "$TMP/caddy.tar.gz" "$TMP/caddy" "$TMP/LICENSE" "$TMP/README.md"; rmdir "$TMP"' EXIT
curl -fsSL https://github.com/caddyserver/caddy/releases/download/v2.8.4/caddy_2.8.4_linux_amd64.tar.gz -o "$TMP/caddy.tar.gz"
printf '%s  %s\n' b8bec15d14fb033562af9f207850027bcbaa1f891edc9efe00d38bf39e1bf9944f8b6b8eba041ddd4c171cd70c905174c704d705be2f23bc678fe1eaf37a2485 "$TMP/caddy.tar.gz" | sha512sum -c -
tar -xzf "$TMP/caddy.tar.gz" -C "$TMP" caddy
sudo install -m 0755 "$TMP/caddy" /usr/local/bin/caddy
caddy version | grep '^v2.8.4 '

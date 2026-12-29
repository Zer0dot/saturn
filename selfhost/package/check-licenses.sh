#!/usr/bin/env bash
# Fail unless a bundle's license directory is complete.
# Usage: check-licenses.sh <dir> <file[:pattern]>...
# Each file must be non-empty and match the grep pattern, if one is given.
set -euo pipefail

dir="$1"
shift
for entry in "$@"; do
    file="${entry%%:*}" pattern=""
    case "${entry}" in *:*) pattern="${entry#*:}" ;; esac
    if [ ! -s "${dir}/${file}" ] || ! grep -q -- "${pattern}" "${dir}/${file}"; then
        echo "ERROR: ${dir}/${file} is missing or lacks '${pattern}'" >&2
        exit 1
    fi
done

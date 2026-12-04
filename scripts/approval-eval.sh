#!/usr/bin/env bash
# Run the live approval eval locally; needs JEV_API_KEY + OPENROUTER_API_KEY,
# from the environment or SATURN_EVAL_ENV (default ~/.config/saturn/eval.env).
# Args pass through, e.g. --only bd01-cargo-test --dry-run
set -euo pipefail
env_file="${SATURN_EVAL_ENV:-$HOME/.config/saturn/eval.env}"
if [[ -z "${JEV_API_KEY:-}" && -r "$env_file" ]]; then
  set -a
  # shellcheck source=/dev/null
  . "$env_file"
  set +a
fi
cd "$(dirname "$0")/../saturn"
export SATURN_EVAL_CHEAP_MODEL="${SATURN_EVAL_CHEAP_MODEL:-openrouter:z-ai/glm-5.3-flash}"
exec cargo run --features approval-eval --bin approval_eval -- \
  --backends cascade --jev-allow-below 0.2 --concurrency 4 --strict "$@"

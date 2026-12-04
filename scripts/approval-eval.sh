#!/usr/bin/env bash
# Run the live approval eval locally; needs JEV_API_KEY + OPENROUTER_API_KEY.
# Args pass through, e.g. --only bd01-cargo-test --dry-run
set -euo pipefail
cd "$(dirname "$0")/../saturn"
export SATURN_EVAL_CHEAP_MODEL="${SATURN_EVAL_CHEAP_MODEL:-openrouter:z-ai/glm-5.3-flash}"
exec cargo run --features approval-eval --bin approval_eval -- \
  --backends cascade --jev-allow-below 0.2 --concurrency 4 --strict "$@"

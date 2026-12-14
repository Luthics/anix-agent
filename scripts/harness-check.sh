#!/usr/bin/env bash
# Deterministic Harness Engineering verification gate for anix-agent.
# Usage:
#   ./scripts/harness-check.sh         # full fast harness (dist freshness + bun test + contract/fitness/http tests)
#   ./scripts/harness-check.sh --fast  # skip slow cargo compile when only web/docs changed

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
FAST_MODE=0
if [[ "${1:-}" == "--fast" ]]; then
  FAST_MODE=1
fi

cd "$REPO_ROOT"

echo "[harness] 1/4 Checking embedded WebUI dist/ freshness..."
if git status --porcelain -- crates/anix-web/web/src | grep -q .; then
  if ! git status --porcelain -- crates/anix-web/web/dist | grep -q .; then
    # Also allow if dist/index.html is strictly newer than every file in web/src
    newest_src="$(find crates/anix-web/web/src -type f -newer crates/anix-web/web/dist/index.html 2>/dev/null | head -n 1 || true)"
    if [[ -n "$newest_src" ]]; then
      echo "[harness] FAIL: WebUI source changed ($newest_src) but crates/anix-web/web/dist/ was not rebuilt." >&2
      echo "          Run: (cd crates/anix-web/web && bun run build)" >&2
      exit 1
    fi
  fi
fi

echo "[harness] 2/4 Running WebUI contract & unit tests (bun test)..."
(cd crates/anix-web/web && bun test)

echo "[harness] 3/4 Checking shell script syntax..."
sh -n install.sh
bash -n scripts/*.sh .githooks/pre-push

if [[ "$FAST_MODE" -eq 1 ]]; then
  if ! git status --porcelain -- '*.rs' 'Cargo.toml' 'crates/*/Cargo.toml' | grep -q .; then
    echo "[harness] --fast: no Rust changes detected; skipping cargo harness tests."
    exit 0
  fi
fi

echo "[harness] 4/4 Running Rust architecture, wire-contract, and HTTP auth-matrix harness tests..."
cargo test --test harness_architecture
cargo test -p anix-web --test wire_contract --test harness_http

echo "[harness] PASS: all deterministic harness checks succeeded."

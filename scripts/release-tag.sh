#!/usr/bin/env bash
# Safe annotated release tag creator for anix-agent.
# Runs scripts/check-release-version.sh --require-clean before creating the git tag.
#
# Usage:
#   scripts/release-tag.sh v0.0.6

set -euo pipefail

if [[ $# -ne 1 ]]; then
  echo "Usage: $0 <vX.Y.Z>" >&2
  exit 2
fi

TAG="$1"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

"${SCRIPT_DIR}/check-release-version.sh" --require-clean "$TAG"

if git -C "$REPO_ROOT" rev-parse -q --verify "refs/tags/${TAG}" >/dev/null; then
  echo "ERROR: tag '${TAG}' already exists locally." >&2
  exit 1
fi

git -C "$REPO_ROOT" tag -a "$TAG" -m "Release ${TAG}"
echo "Created release tag '${TAG}' at $(git -C "$REPO_ROOT" rev-parse --short HEAD)."
echo "Push when ready: git push origin main ${TAG}"

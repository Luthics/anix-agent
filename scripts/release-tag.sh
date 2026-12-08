#!/usr/bin/env bash
# Safe annotated release tag creator for anix-agent (protected-`main` friendly).
#
# Workflow:
#   1. Bump `[workspace.package] version` in Cargo.toml (removing `-dev`) via PR and merge into `main`.
#   2. `git fetch origin`
#   3. `scripts/release-tag.sh v0.0.6`        (tags `origin/main` by default; never pushes `main`)
#   4. `git push origin v0.0.6`
#
# Usage:
#   scripts/release-tag.sh <vX.Y.Z> [git-ref]

set -euo pipefail

if [[ $# -lt 1 || $# -gt 2 ]]; then
  echo "Usage: $0 <vX.Y.Z> [git-ref]" >&2
  exit 2
fi

TAG="$1"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

if [[ $# -eq 2 ]]; then
  TARGET_REF="$2"
elif git -C "$REPO_ROOT" rev-parse -q --verify "refs/remotes/origin/main" >/dev/null; then
  TARGET_REF="origin/main"
else
  TARGET_REF="HEAD"
fi

if ! TARGET_SHA="$(git -C "$REPO_ROOT" rev-parse -q --verify "${TARGET_REF}^{commit}")"; then
  echo "ERROR: target ref '${TARGET_REF}' does not resolve to a commit. Run 'git fetch origin' first." >&2
  exit 1
fi

# Guard against tagging commits that are not yet merged into origin/main.
if git -C "$REPO_ROOT" rev-parse -q --verify "refs/remotes/origin/main" >/dev/null; then
  if ! git -C "$REPO_ROOT" merge-base --is-ancestor "$TARGET_SHA" "refs/remotes/origin/main"; then
    echo "ERROR: '${TARGET_REF}' (${TARGET_SHA:0:7}) is not merged into 'origin/main'." >&2
    echo "       Merge your version-bump PR into 'main', run 'git fetch origin', then re-run this script." >&2
    exit 1
  fi
fi

"${SCRIPT_DIR}/check-release-version.sh" --rev "$TARGET_SHA" "$TAG"

if git -C "$REPO_ROOT" rev-parse -q --verify "refs/tags/${TAG}" >/dev/null; then
  echo "ERROR: tag '${TAG}' already exists locally." >&2
  exit 1
fi

git -C "$REPO_ROOT" tag -a "$TAG" "$TARGET_SHA" -m "Release ${TAG}"
echo "Created release tag '${TAG}' at ${TARGET_REF} (${TARGET_SHA:0:7})."
echo "Push tag when ready (main is never pushed): git push origin ${TAG}"

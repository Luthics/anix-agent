#!/usr/bin/env bash
# Release & tag version guard for anix-agent.
#
# Enforces:
#   1. [workspace.package] version in Cargo.toml does NOT contain `-dev`
#   2. Every member crate inherits `version.workspace = true`
#   3. If a tag (e.g. `v0.0.6`) is passed:
#      - Tag itself does NOT contain `-dev`
#      - Tag matches `v<Cargo.toml version>`
#   4. Optional `--require-clean` ensures the git working tree is clean
#   5. Optional `--rev <git-rev>` inspects Cargo.toml at a specific git commit (used by pre-push hook)
#
# Usage:
#   scripts/check-release-version.sh [--require-clean] [--rev <sha>] [vX.Y.Z]

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
REQUIRE_CLEAN=0
GIT_REV=""
TAG=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --require-clean)
      REQUIRE_CLEAN=1
      shift
      ;;
    --rev)
      if [[ $# -lt 2 ]]; then
        echo "ERROR: --rev requires an argument" >&2
        exit 2
      fi
      GIT_REV="$2"
      shift 2
      ;;
    -h|--help)
      sed -n '2,16p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    -*)
      echo "ERROR: unknown flag '$1'" >&2
      exit 2
      ;;
    *)
      if [[ -n "$TAG" ]]; then
        echo "ERROR: unexpected extra argument '$1'" >&2
        exit 2
      fi
      TAG="$1"
      shift
      ;;
  esac
done

read_file() {
  local rel="$1"
  if [[ -n "$GIT_REV" ]]; then
    git -C "$REPO_ROOT" show "${GIT_REV}:${rel}"
  else
    cat "${REPO_ROOT}/${rel}"
  fi
}

extract_workspace_version() {
  awk '
    /^\[workspace\.package\]/ { in_ws=1; next }
    /^\[/ { in_ws=0 }
    in_ws && /^[[:space:]]*version[[:space:]]*=/ {
      line = $0
      sub(/^[[:space:]]*version[[:space:]]*=[[:space:]]*"/, "", line)
      sub(/".*$/, "", line)
      print line
      exit
    }
  '
}

if [[ "$REQUIRE_CLEAN" -eq 1 ]]; then
  if [[ -n "$(git -C "$REPO_ROOT" status --porcelain)" ]]; then
    echo "ERROR: git working tree is not clean. Commit or stash changes before tagging a release." >&2
    exit 1
  fi
fi

ROOT_TOML="$(read_file "Cargo.toml")"
VERSION="$(printf '%s\n' "$ROOT_TOML" | extract_workspace_version)"

if [[ -z "$VERSION" ]]; then
  echo "ERROR: failed to read [workspace.package] version from Cargo.toml" >&2
  exit 1
fi

if [[ "$VERSION" == *-dev* ]]; then
  echo "ERROR: Cargo.toml version is '${VERSION}' (contains '-dev')." >&2
  echo "       Remove '-dev' in Cargo.toml (e.g. '${VERSION%%-dev*}') and commit before tagging a release." >&2
  exit 1
fi

if [[ ! "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]]; then
  echo "ERROR: Cargo.toml version '${VERSION}' is not valid SemVer." >&2
  exit 1
fi

# Verify root [package] and every crates/*/Cargo.toml inherit version.workspace = true
if ! printf '%s\n' "$ROOT_TOML" | grep -Eq '^[[:space:]]*version\.workspace[[:space:]]*=[[:space:]]*true'; then
  echo "ERROR: root [package] in Cargo.toml must set 'version.workspace = true'" >&2
  exit 1
fi

if [[ -n "$GIT_REV" ]]; then
  MEMBER_TOMLS="$(git -C "$REPO_ROOT" ls-tree -r --name-only "$GIT_REV" crates | grep -E '^crates/[^/]+/Cargo\.toml$' || true)"
else
  MEMBER_TOMLS="$(cd "$REPO_ROOT" && ls crates/*/Cargo.toml 2>/dev/null || true)"
fi

for toml_path in $MEMBER_TOMLS; do
  if ! read_file "$toml_path" | grep -Eq '^[[:space:]]*version\.workspace[[:space:]]*=[[:space:]]*true'; then
    echo "ERROR: '${toml_path}' does not inherit 'version.workspace = true'" >&2
    exit 1
  fi
done

if [[ -n "$TAG" ]]; then
  if [[ "$TAG" == *-dev* ]]; then
    echo "ERROR: release tag '${TAG}' must not contain '-dev'." >&2
    exit 1
  fi
  if [[ "$TAG" != "v${VERSION}" ]]; then
    echo "ERROR: tag '${TAG}' does not match Cargo.toml workspace version 'v${VERSION}'." >&2
    echo "       Update [workspace.package] version in Cargo.toml to '${TAG#v}' first." >&2
    exit 1
  fi
fi

echo "OK: release version '${VERSION}'${TAG:+ matches tag '${TAG}'} (no '-dev', all workspace crates aligned)."

#!/usr/bin/env sh
# One-line installer for anix-tui (https://github.com/Luthics/anix-tui)
# Usage (public repo):
#   curl -fsSL https://raw.githubusercontent.com/Luthics/anix-tui/main/install.sh | sh
#
# Usage (private repo, using GitHub CLI or GITHUB_TOKEN/GH_TOKEN):
#   gh api repos/Luthics/anix-tui/contents/install.sh -H "Accept: application/vnd.github.raw" | sh
#
# Options / environment overrides:
#   --version vX.Y.Z          / ANIX_TUI_VERSION=v0.0.5     Pin anix-tui release tag (default: latest)
#   --anix-version vX.Y.Z     / ANIX_VERSION=v0.0.14        Pin anix runtime release tag when bootstrapping anix
#   --prefix DIR              / ANIX_PREFIX=$HOME/.local    Install prefix (default: ~/.local)
#   --tui-only                / ANIX_TUI_ONLY=1             Install anix-tui only (do not bootstrap anix)
#   --with-anix               / ANIX_WITH_ANIX=1            Install/upgrade anix even if already present
#   ANIX_TUI_REPO=Luthics/anix-tui
#   ANIX_REPO=Luthics/anix
#   GITHUB_TOKEN / GH_TOKEN   Optional GitHub token (needed if repo is private and `gh` is absent)
set -eu

REPO="${ANIX_TUI_REPO:-Luthics/anix-tui}"
ANIX_REPO="${ANIX_REPO:-Luthics/anix}"
PREFIX="${ANIX_PREFIX:-$HOME/.local}"
VERSION="${ANIX_TUI_VERSION:-}"
ANIX_VERSION="${ANIX_VERSION:-}"
TUI_ONLY="${ANIX_TUI_ONLY:-0}"
WITH_ANIX="${ANIX_WITH_ANIX:-0}"
TOKEN="${GITHUB_TOKEN:-${GH_TOKEN:-}}"

while [ "$#" -gt 0 ]; do
  case "$1" in
    --version)
      shift
      [ "$#" -gt 0 ] || { echo "install.sh: --version requires an argument" >&2; exit 2; }
      VERSION="$1"
      ;;
    --anix-version)
      shift
      [ "$#" -gt 0 ] || { echo "install.sh: --anix-version requires an argument" >&2; exit 2; }
      ANIX_VERSION="$1"
      WITH_ANIX=1
      ;;
    --prefix)
      shift
      [ "$#" -gt 0 ] || { echo "install.sh: --prefix requires an argument" >&2; exit 2; }
      PREFIX="$1"
      ;;
    --tui-only)
      TUI_ONLY=1
      ;;
    --with-anix)
      WITH_ANIX=1
      ;;
    -h|--help)
      sed -n '2,17p' "$0" 2>/dev/null || echo "Usage: install.sh [--version vX.Y.Z] [--anix-version vX.Y.Z] [--prefix DIR] [--tui-only | --with-anix]"
      exit 0
      ;;
    *)
      echo "install.sh: unknown option: $1" >&2
      exit 2
      ;;
  esac
  shift
done

say() {
  printf '%s\n' "$*"
}

die() {
  printf 'install.sh: error: %s\n' "$*" >&2
  exit 1
}

need_cmd() {
  command -v "$1" >/dev/null 2>&1 || die "required command not found: $1"
}

fetch() {
  url="$1"
  dest="$2"
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL --retry 3 --retry-delay 1 -o "$dest" "$url"
  elif command -v wget >/dev/null 2>&1; then
    wget -qO "$dest" "$url"
  else
    die "neither curl nor wget is installed"
  fi
}

detect_target() {
  os="$(uname -s)"
  arch="$(uname -m)"

  case "$os" in
    Darwin)
      case "$arch" in
        arm64|aarch64) echo "aarch64-apple-darwin" ;;
        x86_64|amd64)  echo "x86_64-apple-darwin" ;;
        *) die "unsupported macOS architecture: $arch" ;;
      esac
      ;;
    Linux)
      case "$arch" in
        x86_64|amd64)  echo "x86_64-unknown-linux-musl" ;;
        aarch64|arm64) echo "aarch64-unknown-linux-musl" ;;
        *) die "unsupported Linux architecture: $arch" ;;
      esac
      ;;
    *)
      die "unsupported operating system: $os (supported: macOS, Linux)"
      ;;
  esac
}

resolve_latest_version() {
  # 1. Public redirect (avoids GitHub API rate limit)
  if command -v curl >/dev/null 2>&1; then
    eff="$(curl -fsSL -o /dev/null -w '%{url_effective}' "https://github.com/${REPO}/releases/latest" 2>/dev/null || true)"
    tag="${eff##*/}"
    case "$tag" in
      v*) printf '%s' "$tag"; return 0 ;;
    esac
  fi
  # 2. Private repo via GITHUB_TOKEN / GH_TOKEN
  if [ -n "$TOKEN" ] && command -v curl >/dev/null 2>&1; then
    tag="$(curl -fsSL -H "Authorization: Bearer ${TOKEN}" -H "Accept: application/vnd.github+json" \
      "https://api.github.com/repos/${REPO}/releases/latest" 2>/dev/null \
      | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1 || true)"
    case "$tag" in
      v*) printf '%s' "$tag"; return 0 ;;
    esac
  fi
  # 3. Private repo via authenticated `gh` CLI
  if command -v gh >/dev/null 2>&1; then
    tag="$(gh release view -R "$REPO" --json tagName -q .tagName 2>/dev/null || true)"
    case "$tag" in
      v*) printf '%s' "$tag"; return 0 ;;
    esac
  fi
  printf '%s' "v0.0.5"
}

download_release_assets() {
  dest_dir="$1"
  archive_name="$2"
  base_url="https://github.com/${REPO}/releases/download/${VERSION}"

  # Fast path: public direct download
  if fetch "${base_url}/${archive_name}" "${dest_dir}/${archive_name}" 2>/dev/null \
     && fetch "${base_url}/SHA256SUMS.txt" "${dest_dir}/SHA256SUMS.txt" 2>/dev/null; then
    return 0
  fi

  # Private repo fallback 1: authenticated `gh` CLI
  if command -v gh >/dev/null 2>&1 && gh auth status >/dev/null 2>&1; then
    say "    Direct download unavailable (private repo?); downloading via gh CLI ..."
    gh release download "$VERSION" -R "$REPO" \
      -p "$archive_name" \
      -p "SHA256SUMS.txt" \
      -D "$dest_dir" --clobber
    return 0
  fi

  # Private repo fallback 2: GitHub API with GITHUB_TOKEN / GH_TOKEN
  if [ -n "$TOKEN" ] && command -v curl >/dev/null 2>&1; then
    say "    Direct download unavailable; downloading via GitHub API token ..."
    rel_json="${dest_dir}/release.json"
    curl -fsSL -H "Authorization: Bearer ${TOKEN}" -H "Accept: application/vnd.github+json" \
      "https://api.github.com/repos/${REPO}/releases/tags/${VERSION}" -o "$rel_json"
    for asset in "$archive_name" "SHA256SUMS.txt"; do
      asset_url="$(awk -v name="$asset" '
        /"url":/ { last_url = $0 }
        index($0, "\"name\": \"" name "\"") > 0 {
          sub(/.*"url":[[:space:]]*"/, "", last_url)
          sub(/".*/, "", last_url)
          print last_url
          exit
        }
      ' "$rel_json")"
      [ -n "$asset_url" ] || die "asset ${asset} not found in release ${VERSION}"
      curl -fsSL -H "Authorization: Bearer ${TOKEN}" -H "Accept: application/octet-stream" \
        -o "${dest_dir}/${asset}" "$asset_url"
    done
    return 0
  fi

  die "failed to download ${archive_name} from ${REPO} (${VERSION}). If the repo is private, log in with 'gh auth login' or export GITHUB_TOKEN."
}

verify_sha256() {
  archive_path="$1"
  sums_path="$2"
  archive_name="$(basename "$archive_path")"
  expected="$(awk -v f="$archive_name" '$2 == f || $2 == ("*" f) { print $1; exit }' "$sums_path")"
  [ -n "$expected" ] || die "checksum entry for ${archive_name} not found in SHA256SUMS.txt"

  if command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "$archive_path" | awk '{ print $1 }')"
  elif command -v shasum >/dev/null 2>&1; then
    actual="$(shasum -a 256 "$archive_path" | awk '{ print $1 }')"
  else
    say "Warning: neither sha256sum nor shasum found; skipping checksum verification."
    return 0
  fi

  [ "$actual" = "$expected" ] || die "SHA-256 mismatch for ${archive_name} (expected ${expected}, got ${actual})"
}

need_cmd tar

TARGET="$(detect_target)"
if [ -z "$VERSION" ]; then
  VERSION="$(resolve_latest_version)"
fi

ARCHIVE="anix-tui-${VERSION}-${TARGET}.tar.gz"
TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/anix-tui-install.XXXXXX")"
trap 'rm -rf "$TMP_DIR"' EXIT INT TERM

say "==> Installing anix-tui ${VERSION} (${TARGET})"
download_release_assets "${TMP_DIR}" "${ARCHIVE}"

say "==> Verifying SHA-256 checksum ..."
verify_sha256 "${TMP_DIR}/${ARCHIVE}" "${TMP_DIR}/SHA256SUMS.txt"

say "==> Extracting and installing into ${PREFIX}/bin ..."
tar -xzf "${TMP_DIR}/${ARCHIVE}" -C "${TMP_DIR}"
STAGE="${TMP_DIR}/anix-tui-${VERSION}-${TARGET}"
[ -f "${STAGE}/bin/anix-tui" ] || die "unexpected archive layout: missing ${STAGE}/bin/anix-tui"

mkdir -p "${PREFIX}/bin"
TMP_BIN="${PREFIX}/bin/.anix-tui.new.$$"
install -m 0755 "${STAGE}/bin/anix-tui" "${TMP_BIN}"
mv -f "${TMP_BIN}" "${PREFIX}/bin/anix-tui"

# Bootstrap underlying `anix` runtime via `anix-tui update --anix-only` (unified Rust installer).
if [ "$TUI_ONLY" != "1" ]; then
  HAS_ANIX=0
  if [ -x "${PREFIX}/bin/anix" ] || command -v anix >/dev/null 2>&1; then
    HAS_ANIX=1
  fi
  if [ "$HAS_ANIX" = "0" ] || [ "$WITH_ANIX" = "1" ]; then
    say ""
    say "==> Bootstrapping Anix runtime (${ANIX_REPO}) via anix-tui update ..."
    if [ -n "$ANIX_VERSION" ]; then
      ANIX_REPO="${ANIX_REPO}" "${PREFIX}/bin/anix-tui" update --anix-only --prefix "${PREFIX}" --anix-version "${ANIX_VERSION}"
    elif [ "$WITH_ANIX" = "1" ]; then
      ANIX_REPO="${ANIX_REPO}" "${PREFIX}/bin/anix-tui" update --anix-only --prefix "${PREFIX}" --force
    else
      ANIX_REPO="${ANIX_REPO}" "${PREFIX}/bin/anix-tui" update --anix-only --prefix "${PREFIX}"
    fi
  fi
fi

say ""
say "Installed anix-tui successfully:"
say "  $("${PREFIX}/bin/anix-tui" --version)"
if [ -x "${PREFIX}/bin/anix" ]; then
  say "  $("${PREFIX}/bin/anix" --version)"
elif command -v anix >/dev/null 2>&1; then
  say "  $(anix --version)"
fi
say "  Binary: ${PREFIX}/bin/anix-tui"

case ":${PATH}:" in
  *":${PREFIX}/bin:"*) ;;
  *)
    say ""
    say "Add ${PREFIX}/bin to your PATH (e.g. in ~/.zshrc or ~/.bashrc):"
    say "  export PATH=\"${PREFIX}/bin:\$PATH\""
    ;;
esac

say ""
say "Next steps:"
say "  1. Verify runtime: anix --doctor"
say "  2. Launch TUI:     anix-tui"
say "  3. Future updates: anix-tui update"

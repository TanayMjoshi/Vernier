#!/bin/sh
# Install the vernier binary.
#
#   curl -fsSL https://raw.githubusercontent.com/TanayMjoshi/Vernier/main/install.sh | sh
#
# Environment variables:
#   VERNIER_VERSION      release tag to install, e.g. v0.2.0 (default: latest)
#   VERNIER_INSTALL_DIR  where to put the binary (default: ~/.local/bin)
#
# Works on Linux (x86_64, arm64), macOS (Intel, Apple Silicon) and Windows
# under Git Bash / MSYS2. Verifies the download against the release's SHA256SUMS.

set -eu

REPO="TanayMjoshi/Vernier"
VERSION="${VERNIER_VERSION:-latest}"
INSTALL_DIR="${VERNIER_INSTALL_DIR:-$HOME/.local/bin}"

say() { printf 'vernier-install: %s\n' "$*" >&2; }
die() { say "error: $*"; exit 1; }

case "$(uname -s)" in
  Linux) os=unknown-linux-musl ;;
  Darwin) os=apple-darwin ;;
  MINGW* | MSYS* | CYGWIN*) os=pc-windows-msvc ;;
  *) die "unsupported OS: $(uname -s). Build from source: cargo install --git https://github.com/$REPO" ;;
esac

case "$(uname -m)" in
  x86_64 | amd64) arch=x86_64 ;;
  arm64 | aarch64) arch=aarch64 ;;
  *) die "unsupported CPU: $(uname -m). Build from source: cargo install --git https://github.com/$REPO" ;;
esac

if [ "$os" = pc-windows-msvc ]; then
  arch=x86_64 # Windows on Arm runs x86_64 binaries through emulation.
  ext=zip
  exe=vernier.exe
else
  ext=tar.gz
  exe=vernier
fi
target="$arch-$os"
asset="vernier-$target.$ext"

# VERNIER_DOWNLOAD_BASE (a URL or local directory) lets CI test this script
# against a local build.
if [ -n "${VERNIER_DOWNLOAD_BASE:-}" ]; then
  base="$VERNIER_DOWNLOAD_BASE"
elif [ "$VERSION" = latest ]; then
  base="https://github.com/$REPO/releases/latest/download"
else
  base="https://github.com/$REPO/releases/download/$VERSION"
fi

download() {
  case "$1" in
    http://* | https://*) ;;
    *) cp "$1" "$2"; return ;; # a local directory (used by CI)
  esac
  if command -v curl > /dev/null 2>&1; then
    curl -fsSL "$1" -o "$2"
  elif command -v wget > /dev/null 2>&1; then
    wget -q "$1" -O "$2"
  else
    die "need curl or wget"
  fi
}

sha256() {
  if command -v sha256sum > /dev/null 2>&1; then
    sha256sum "$1" | cut -d' ' -f1
  elif command -v shasum > /dev/null 2>&1; then
    shasum -a 256 "$1" | cut -d' ' -f1
  else
    die "need sha256sum or shasum to verify the download"
  fi
}

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT INT TERM

say "downloading $asset ($VERSION)"
download "$base/$asset" "$tmp/$asset" || die "download failed: $base/$asset"
download "$base/SHA256SUMS" "$tmp/SHA256SUMS" || die "download failed: $base/SHA256SUMS"

expected="$(grep " \*\{0,1\}$asset\$" "$tmp/SHA256SUMS" | cut -d' ' -f1)"
[ -n "$expected" ] || die "$asset is not listed in SHA256SUMS"
actual="$(sha256 "$tmp/$asset")"
[ "$expected" = "$actual" ] || die "checksum mismatch for $asset (expected $expected, got $actual)"

if [ "$ext" = zip ]; then
  if command -v unzip > /dev/null 2>&1; then
    unzip -q "$tmp/$asset" -d "$tmp"
  else
    # Git Bash ships without unzip; PowerShell can extract, but needs Windows paths.
    wtmp="$tmp"
    command -v cygpath > /dev/null 2>&1 && wtmp="$(cygpath -w "$tmp")"
    powershell.exe -NoProfile -Command "Expand-Archive -Path '$wtmp\\$asset' -DestinationPath '$wtmp'"
  fi
else
  tar -xzf "$tmp/$asset" -C "$tmp"
fi

mkdir -p "$INSTALL_DIR"
cp "$tmp/vernier-$target/$exe" "$INSTALL_DIR/$exe"
chmod +x "$INSTALL_DIR/$exe"
say "installed $("$INSTALL_DIR/$exe" --version) to $INSTALL_DIR/$exe"

case ":$PATH:" in
  *":$INSTALL_DIR:"*) ;;
  *) say "note: $INSTALL_DIR is not on your PATH; add it, e.g. export PATH=\"$INSTALL_DIR:\$PATH\"" ;;
esac

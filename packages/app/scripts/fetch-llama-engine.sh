#!/usr/bin/env bash
#
# Downloads and installs the pinned `llama-server` engine used to run local
# text cleanup GGUF models on-device (`backend::native::cleanup`).
#
# Only `llama-server` and the shared libraries it directly depends on are
# copied into the destination directory, which `cleanup::resolve_binary`
# discovers at runtime:
#   - default (dev): `<app_data>/bin/llama/`
#   - release CI: staged per target and copied by `bundle-macos.sh --llama-dir`
#     into `Contents/Resources/bin/llama/` (isolated from `crispasr`'s ggml
#     dylibs in `Contents/Resources/bin/`).
#
# Usage: packages/app/scripts/fetch-llama-engine.sh [dest_dir]
# Default dest: ~/Library/Application Support/io.voxfusion.app/bin/llama (macOS)
#               ~/.local/share/io.voxfusion.app/bin/llama (Linux)
#
# Env:
#   LLAMA_ARCH     target arch: arm64 | x86_64 (default: host arch)
#   LLAMA_TAG      ggml-org/llama.cpp release tag (default: pinned below)
set -euo pipefail

LLAMA_TAG="${LLAMA_TAG:-b12844}"
OS="$(uname -s)"
ARCH="${LLAMA_ARCH:-$(uname -m)}"

case "$OS" in
  Darwin)
    DEFAULT_DEST="$HOME/Library/Application Support/io.voxfusion.app/bin/llama"
    case "$ARCH" in
      arm64|aarch64)
        ASSET="llama-${LLAMA_TAG}-bin-macos-arm64.tar.gz"
        EXPECTED_SHA256="755d6a9a449aa6463641030a78b1f2be038a02688ac343f4637188f263738cae"
        ;;
      x86_64|x64)
        ASSET="llama-${LLAMA_TAG}-bin-macos-x64.tar.gz"
        EXPECTED_SHA256="8e03f78d9158339dba10fa66dd1697c74245141e29e0ce871435d2a384b244cf"
        ;;
      *)
        echo "Unsupported macOS arch: $ARCH" >&2
        exit 1
        ;;
    esac
    ;;
  Linux)
    DEFAULT_DEST="${XDG_DATA_HOME:-$HOME/.local/share}/io.voxfusion.app/bin/llama"
    case "$ARCH" in
      x86_64|x64)
        ASSET="llama-${LLAMA_TAG}-bin-ubuntu-x64.tar.gz"
        EXPECTED_SHA256=""
        ;;
      *)
        echo "Unsupported Linux arch: $ARCH" >&2
        exit 1
        ;;
    esac
    ;;
  *)
    echo "Unsupported OS: $OS" >&2
    exit 1
    ;;
esac

DEST_DIR="${1:-$DEFAULT_DEST}"
URL="https://github.com/ggml-org/llama.cpp/releases/download/${LLAMA_TAG}/${ASSET}"

WORK_DIR="$(mktemp -d)"
trap 'rm -rf "$WORK_DIR"' EXIT

ARCHIVE="$WORK_DIR/$ASSET"
echo "==> Downloading $URL"
curl -fSL --retry 3 --retry-delay 2 "$URL" -o "$ARCHIVE"

if [ "$LLAMA_TAG" = "b12844" ] && [ -n "$EXPECTED_SHA256" ]; then
  if command -v shasum >/dev/null 2>&1; then
    ACTUAL_SHA256="$(shasum -a 256 "$ARCHIVE" | awk '{print $1}')"
  else
    ACTUAL_SHA256="$(sha256sum "$ARCHIVE" | awk '{print $1}')"
  fi
  if [ "$ACTUAL_SHA256" != "$EXPECTED_SHA256" ]; then
    echo "Checksum mismatch for $ASSET: expected $EXPECTED_SHA256, got $ACTUAL_SHA256" >&2
    exit 1
  fi
  echo "==> SHA-256 verified: $ACTUAL_SHA256"
fi

EXTRACT_DIR="$WORK_DIR/extracted"
mkdir -p "$EXTRACT_DIR"
tar -xzf "$ARCHIVE" -C "$EXTRACT_DIR"

SERVER_BIN="$(find "$EXTRACT_DIR" -name llama-server -type f | head -1)"
if [ -z "$SERVER_BIN" ]; then
  echo "llama-server binary not found inside $ASSET" >&2
  exit 1
fi
SRC_DIR="$(dirname "$SERVER_BIN")"

rm -rf "$DEST_DIR"
mkdir -p "$DEST_DIR"

cp -a "$SRC_DIR/llama-server" "$DEST_DIR/"
chmod 755 "$DEST_DIR/llama-server"

# Copy only the shared libraries llama-server depends on (plus their versioned
# targets and symlinks). Exclude unrelated CLI tool impl libraries.
if [ "$OS" = "Darwin" ]; then
  PATTERNS=(
    'libllama-server-impl*.dylib'
    'libllama-common*.dylib'
    'libllama.*.dylib'
    'libllama.dylib'
    'libmtmd*.dylib'
    'libggml*.dylib'
  )
else
  PATTERNS=(
    'libllama-server-impl*.so*'
    'libllama-common*.so*'
    'libllama.so*'
    'libmtmd*.so*'
    'libggml*.so*'
  )
fi

shopt -s nullglob
for pattern in "${PATTERNS[@]}"; do
  for match in "$SRC_DIR"/$pattern; do
    cp -a "$match" "$DEST_DIR/"
  done
done
shopt -u nullglob

if [ -f "$SRC_DIR/LICENSE" ]; then
  cp "$SRC_DIR/LICENSE" "$DEST_DIR/LICENSE.txt"
fi

echo "==> Installed llama-server engine into: $DEST_DIR"
ls -la "$DEST_DIR"
